//! The NodeOS shell: text commands, command files and foreground programs.
#![no_std]
#![no_main]
extern crate alloc;
mod files;
mod lineedit;
mod redirect;
mod syntax;
use alloc::{format, string::String, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use libnode::abi::{proto, Signals, WaitItem};
use libnode::process::Process;
use libnode::sync::SpinLock;
use libnode::{println, Channel, Env, Message};
use syntax::{Connector, Piece, RedirectKind, Word};
libnode::main! {fn main(env:Env)->i32{run(env)}}
struct Session {
    console: Channel,
    files: Option<Channel>,
    display: Option<Channel>,
    audio: Option<Channel>,
    network: Option<Channel>,
    cwd: String,
    previous: String,
    history: Vec<String>,
    /// Shell variables. Exported ones are passed to every program started.
    vars: Vec<Variable>,
    /// Exit status of the last command, `$?`: 0 is success.
    status: i32,
    /// Programs started with `&`: job number, command, process.
    jobs: Vec<(u32, String, Process)>,
}
struct Variable {
    name: String,
    value: String,
    exported: bool,
}
impl Session {
    fn var(&self, name: &str) -> Option<&str> {
        self.vars.iter().find(|v| v.name == name).map(|v| v.value.as_str())
    }
    fn set_var(&mut self, name: &str, value: &str, export: bool) {
        match self.vars.iter_mut().find(|v| v.name == name) {
            Some(var) => {
                var.value = String::from(value);
                var.exported |= export;
            }
            None => self.vars.push(Variable { name: name.into(), value: value.into(), exported: export }),
        }
    }
    /// The exported variables as `NAME=value` strings.
    fn environment(&self) -> Vec<String> {
        self.vars.iter().filter(|v| v.exported).map(|v| format!("{}={}", v.name, v.value)).collect()
    }
}

/// Whether the current built-in reported a failure; its exit status.
static FAILED: AtomicBool = AtomicBool::new(false);
/// Output of a built-in whose output is redirected to a file.
static CAPTURE: SpinLock<Option<Vec<u8>>> = SpinLock::new(None);
/// Stop shell-side output capture before it can exhaust the shell heap.
static CAPTURE_OVERFLOW: AtomicBool = AtomicBool::new(false);
const PIPELINE_OUTPUT_LIMIT: usize = 1024 * 1024;

/// Whether built-in output is being captured for a redirection.
fn capturing() -> bool {
    CAPTURE.lock().is_some()
}

/// Report a failure: always on the screen, never into a redirected file.
fn fail(console: &Channel, text: &str) {
    FAILED.store(true, Ordering::Relaxed);
    console_text(console, text);
}
fn run(mut env: Env) -> i32 {
    let Some(console) = env.take_extra(0).map(Channel::from_handle) else {
        return 1;
    };
    let mut session = Session {
        console,
        files: env.take_extra(0).map(Channel::from_handle),
        display: env.take_extra(0).map(Channel::from_handle),
        audio: env.take_extra(0).map(Channel::from_handle),
        network: env.take_extra(0).map(Channel::from_handle),
        cwd: String::from(HOME),
        previous: String::from(HOME),
        history: Vec::new(),
        vars: Vec::new(),
        status: 0,
        jobs: Vec::new(),
    };
    for (name, value) in [("PATH", COMMANDS), ("HOME", HOME), ("PWD", HOME), ("TERM", "nodeos"), ("SHELL", "/system/boot/shell.nxf")] {
        session.set_var(name, value, true);
    }
    write_text(
        &session.console,
        "\x1b[1mNodeOS\x1b[0m\n\x1b[2mType help to get started.  Tab completes commands.\x1b[0m\n\n",
    );
    println!("shell: ready (fullscreen)");
    loop {
        reap_jobs(&mut session);
        let path = String::from(session.var("PATH").unwrap_or(COMMANDS));
        let line = lineedit::read_line(
            &session.console,
            session.files.as_ref(),
            &session.cwd,
            &path,
            &mut session.history,
        );
        execute(&mut session, &line, 0);
        if !line.trim().is_empty() {
            write_text(&session.console, "\n");
        }
    }
}
/// Write command output: to the screen, or into the capture when a
/// redirection is collecting it.
fn write_text(console: &Channel, text: &str) {
    {
        let mut slot = CAPTURE.lock();
        if let Some(capture) = slot.as_mut() {
            if capture.len().saturating_add(text.len()) <= PIPELINE_OUTPUT_LIMIT {
                capture.extend_from_slice(text.as_bytes());
            } else {
                CAPTURE_OVERFLOW.store(true, Ordering::Relaxed);
            }
            return;
        }
    }
    console_text(console, text);
}

fn console_text(console: &Channel, mut text: &str) {
    // Console requests have finite receive buffers. Keep large grep/pager
    // output bounded without splitting UTF-8 code points between messages.
    while !text.is_empty() {
        let mut end = text.len().min(2048);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let _ = console.call_with(
            Message::new(proto::CONSOLE_WRITE_TEXT).with_payload(text[..end].as_bytes()),
            64,
            0,
        );
        text = &text[end..];
    }
}

fn execute(s: &mut Session, text: &str, depth: usize) {
    let commands = match syntax::parse(text) {
        Ok(commands) => commands,
        Err(error) => {
            console_text(&s.console, &format!("\x1b[31mSyntax: {error}.\x1b[0m\n"));
            println!("shell: syntax rejected");
            s.status = 2;
            return;
        }
    };
    let count = commands.len();
    let mut index = 0;
    while index < commands.len() {
        let connector = commands[index].0;
        let skip = match connector {
            Connector::Always => false,
            Connector::IfSuccess => s.status != 0,
            Connector::IfFailure => s.status == 0,
            Connector::Pipe => {
                console_text(&s.console, "\x1b[31mSyntax: a command is missing next to a shell operator.\x1b[0m\n");
                s.status = 2;
                index += 1;
                continue;
            }
        };
        if skip {
            index += 1;
            while index < commands.len() && commands[index].0 == Connector::Pipe {
                index += 1;
            }
            continue;
        }
        let start = index;
        index += 1;
        while index < commands.len() && commands[index].0 == Connector::Pipe {
            index += 1;
        }
        if index - start == 1 {
            let name = run_command(s, &commands[start].1, depth);
            println!("shell: command complete: {name} (status {})", s.status);
        } else {
            s.status = run_pipeline(s, &commands[start..index], depth);
            println!("shell: command complete: pipeline (status {})", s.status);
        }
    }

    fn run_pipeline(s: &mut Session, stages: &[(Connector, syntax::Command)], depth: usize) -> i32 {
        let mut input: Option<Vec<u8>> = None;
        let mut status = 0;
        for (_, stage) in stages {
            let (stage_status, output) = run_pipeline_stage(s, stage, depth, input.as_deref());
            status = stage_status;
            input = Some(output);
        }
        if let Some(output) = input {
            console_bytes(&s.console, &output);
        }
        status
    }

    fn console_bytes(console: &Channel, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let length = bytes.len().min(2048);
            let _ = console.call_with(
                Message::new(proto::CONSOLE_WRITE_TEXT).with_payload(&bytes[..length]),
                64,
                0,
            );
            bytes = &bytes[length..];
        }
    }
    if depth > 0 {
        println!("shell: source completed ({count} commands)");
    }
}

/// Substitute variables into a word. Unset variables are empty.
fn expand(s: &Session, word: &Word) -> String {
    let mut text = String::new();
    for piece in word {
        match piece {
            Piece::Text(literal) => text.push_str(literal),
            Piece::Var(name) if name == "?" => text.push_str(&format!("{}", s.status)),
            Piece::Var(name) => text.push_str(s.var(name).unwrap_or("")),
        }
    }
    text
}

/// A leading `NAME=value` word, split; `None` for an ordinary word.
fn assignment(s: &Session, word: &Word) -> Option<(String, String)> {
    let Some(Piece::Text(first)) = word.first() else { return None };
    let (name, _) = first.split_once('=')?;
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric());
    if !valid {
        return None;
    }
    let value = expand(s, word);
    Some((String::from(name), String::from(&value[name.len() + 1..])))
}

/// Run one parsed command and set `$?`. Returns its name, for the log.
fn run_command(s: &mut Session, command: &syntax::Command, depth: usize) -> String {
    let mut words = command.words.iter().peekable();
    let mut assignments = Vec::new();
    while let Some(word) = words.peek() {
        let Some(pair) = assignment(s, word) else { break };
        assignments.push(pair);
        words.next();
    }
    let args: Vec<String> = words.map(|word| expand(s, word)).collect();
    let redirects: Vec<(RedirectKind, String)> = command
        .redirects
        .iter()
        .map(|r| (r.kind, files::resolve(&s.cwd, &expand(s, &r.target))))
        .collect();
    // `NAME=value` alone sets shell variables; before a program it sets them
    // for that program only.
    if args.is_empty() {
        for (name, value) in &assignments {
            s.set_var(name, value, false);
        }
        s.status = 0;
        return String::from("assignment");
    }
    let name = args[0].clone();
    if is_builtin(&name) {
        s.status = run_builtin(s, &args, &redirects, depth, false);
    } else {
        s.status = run_program(s, &args, &assignments, &redirects, command.background);
    }
    name
}

/// Say which background jobs have finished, and forget them.
fn reap_jobs(s: &mut Session) {
    s.jobs.retain(|(number, command, process)| {
        let Ok(info) = process.handle().query() else { return false };
        if info.signals & Signals::PROCESS_TERMINATED.0 == 0 {
            return true;
        }
        console_text(&s.console, &format!("[{number}] done ({}) {command}\n", info.exit_code));
        false
    });
}

/// Run a built-in, capturing its output for `>`/`>>`. Returns its status.
fn run_builtin(
    s: &mut Session,
    args: &[String],
    redirects: &[(RedirectKind, String)],
    depth: usize,
    capture_output: bool,
) -> i32 {
    if redirects.iter().any(|(kind, _)| *kind == RedirectKind::In) {
        fail(&s.console, "Input redirection (<) works with programs; shell commands take file names.\n");
        return 1;
    }
    let output = redirects.last().cloned();
    if output.is_some() || capture_output {
        *CAPTURE.lock() = Some(Vec::new());
        CAPTURE_OVERFLOW.store(false, Ordering::Relaxed);
    }
    FAILED.store(false, Ordering::Relaxed);
    command(s, args, depth);
    let mut status = if FAILED.load(Ordering::Relaxed) { 1 } else { 0 };
    if CAPTURE_OVERFLOW.swap(false, Ordering::Relaxed) {
        CAPTURE.lock().take();
        fail(&s.console, "shell: captured output exceeds the 1 MiB limit\n");
        return 1;
    }
    if let Some((kind, path)) = output {
        let captured = CAPTURE.lock().take().unwrap_or_default();
        let Some(files) = s.files.as_ref() else {
            fail(&s.console, "no filesystem connected\n");
            return 1;
        };
        // Every target is written, as a shell does; only the last gets output.
        for (other, target) in &redirects[..redirects.len() - 1] {
            let _ = files::write_file(files, target, b"", *other == RedirectKind::Append);
        }
        if let Err(error) = files::write_file(files, &path, &captured, kind == RedirectKind::Append) {
            show_error(&s.console, &path, error);
            status = 1;
        }
    }
    status
}

fn run_pipeline_stage(
    s: &mut Session,
    command: &syntax::Command,
    depth: usize,
    piped_input: Option<&[u8]>,
) -> (i32, Vec<u8>) {
    let mut words = command.words.iter().peekable();
    let mut assignments = Vec::new();
    while let Some(word) = words.peek() {
        let Some(pair) = assignment(s, word) else { break };
        assignments.push(pair);
        words.next();
    }
    let args: Vec<String> = words.map(|word| expand(s, word)).collect();
    let redirects: Vec<(RedirectKind, String)> = command
        .redirects
        .iter()
        .map(|r| (r.kind, files::resolve(&s.cwd, &expand(s, &r.target))))
        .collect();
    if args.is_empty() {
        for (name, value) in assignments {
            s.set_var(&name, &value, false);
        }
        return (0, Vec::new());
    }

    if is_builtin(&args[0]) {
        let selected_input = if let Some((_, path)) =
            redirects.iter().filter(|(kind, _)| *kind == RedirectKind::In).last()
        {
            let Some(files) = s.files.as_ref() else {
                fail(&s.console, "no filesystem connected\n");
                return (1, Vec::new());
            };
            match files::read_file(files, path, 16 * 1024 * 1024) {
                Ok(bytes) => Some(bytes),
                Err(error) => {
                    show_error(&s.console, path, error);
                    return (1, Vec::new());
                }
            }
        } else {
            piped_input.map(Vec::from)
        };
        if let Some(input) = selected_input.as_deref() {
            if let Some(result) = filter_pipeline_input(&args, input) {
                return finish_pipeline_builtin(s, result, &redirects);
            }
        }
        let status = run_builtin(s, &args, &redirects, depth, true);
        let captured = CAPTURE.lock().take().unwrap_or_default();
        let output_redirected = redirects.iter().any(|(kind, _)| *kind != RedirectKind::In);
        return (status, if output_redirected { Vec::new() } else { captured });
    }

    let (program, arguments) = if args[0] == "run" {
        let Some(program) = args.get(1) else {
            fail(&s.console, "usage: run <program> [args...]\n");
            return (2, Vec::new());
        };
        (program.as_str(), &args[2..])
    } else {
        (args[0].as_str(), &args[1..])
    };
    let Some(fs) = s.files.as_ref() else {
        fail(&s.console, "no filesystem connected\n");
        return (1, Vec::new());
    };
    let path = command_path(s.var("PATH").unwrap_or(COMMANDS), &s.cwd, fs, program);
    let mut environment = s.environment();
    for (key, value) in &assignments {
        environment.retain(|entry| entry.split_once('=').map(|(k, _)| k) != Some(key.as_str()));
        environment.push(format!("{key}={value}"));
    }
    let environment: Vec<&str> = environment.iter().map(String::as_str).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match redirect::run_pipeline_stage(
        &s.console,
        fs,
        s.display.as_ref(),
        s.audio.as_ref(),
        s.network.as_ref(),
        &path,
        &arguments,
        &environment,
        &redirects,
        piped_input,
    ) {
        Ok((process, output)) => {
            println!("shell: foreground {path} (pipeline)");
            wait_foreground(&s.console, &process);
            match process.handle().query() {
                Ok(info) => (info.exit_code as i32, output),
                Err(_) => (1, output),
            }
        }
        Err(error) => {
            show_error(&s.console, program, error);
            (if error == libnode::Error::NotFound { 127 } else { 126 }, Vec::new())
        }
    }
}

fn filter_pipeline_input(args: &[String], input: &[u8]) -> Option<Result<Vec<u8>, libnode::Error>> {
    let name = args.first()?.as_str();
    let lines: Vec<&[u8]> = input
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .collect();
    match name {
        "cat" if args.len() == 1 => Some(Ok(Vec::from(input))),
        "grep" if args.len() == 2 => {
            let pattern = &args[1];
            let mut output = Vec::new();
            for (index, line) in lines.iter().enumerate() {
                if String::from_utf8_lossy(line).contains(pattern) {
                    output.extend_from_slice(format!("{}:", index + 1).as_bytes());
                    output.extend_from_slice(line);
                    if !line.ends_with(b"\n") {
                        output.push(b'\n');
                    }
                }
            }
            Some(Ok(output))
        }
        "head" | "tail" if args.len() == 1 || (args.len() == 3 && args[1] == "-n") => {
            let count = if args.len() == 3 {
                match args[2].parse::<usize>() {
                    Ok(count) => count,
                    Err(_) => return Some(Err(libnode::Error::InvalidArgument)),
                }
            } else {
                10
            };
            let selected = if name == "head" {
                &lines[..lines.len().min(count)]
            } else {
                &lines[lines.len().saturating_sub(count)..]
            };
            let mut output = Vec::new();
            for line in selected {
                output.extend_from_slice(line);
                if !line.ends_with(b"\n") {
                    output.push(b'\n');
                }
            }
            Some(Ok(output))
        }
        "wc" if args.len() == 1 => {
            let mut words = 0usize;
            let mut in_word = false;
            for byte in input {
                if byte.is_ascii_whitespace() {
                    in_word = false;
                } else if !in_word {
                    words += 1;
                    in_word = true;
                }
            }
            let line_count = input.iter().filter(|byte| **byte == b'\n').count();
            Some(Ok(format!("{line_count:>8} {words:>8} {:>10}\n", input.len()).into_bytes()))
        }
        _ => None,
    }
}

fn finish_pipeline_builtin(
    s: &Session,
    result: Result<Vec<u8>, libnode::Error>,
    redirects: &[(RedirectKind, String)],
) -> (i32, Vec<u8>) {
    let output = match result {
        Ok(output) => output,
        Err(error) => {
            show_error(&s.console, "pipeline", error);
            return (1, Vec::new());
        }
    };
    let outputs: Vec<_> = redirects.iter().filter(|(kind, _)| *kind != RedirectKind::In).collect();
    if let Some((kind, path)) = outputs.last() {
        let Some(files) = s.files.as_ref() else {
            fail(&s.console, "no filesystem connected\n");
            return (1, Vec::new());
        };
        for (other, target) in &outputs[..outputs.len() - 1] {
            if let Err(error) = files::write_file(files, target, b"", *other == RedirectKind::Append) {
                show_error(&s.console, target, error);
                return (1, Vec::new());
            }
        }
        if let Err(error) = files::write_file(files, path, &output, *kind == RedirectKind::Append) {
            show_error(&s.console, path, error);
            return (1, Vec::new());
        }
        (0, Vec::new())
    } else {
        (0, output)
    }
}

const BUILTINS: &[&str] = &[
    "font", "help", "echo", "pwd", "cd", "clear", "history", "about", "uptime", "source", "export", "unset",
    "set", "env", "true", "false", "ls", "cat", "write", "append", "mkdir", "rm", "rmdir", "stat", "df", "fstest",
    "touch", "cp", "mv", "grep", "more", "head", "tail", "wc", "find", "jobs", "kill", "snapshot", "rollback",
];

fn is_builtin(name: &str) -> bool {
    BUILTINS.contains(&name)
}

/// Where commands live (docs/LAYOUT.md): the default PATH.
const COMMANDS: &str = "/system/commands";
/// Where the person's files live, and where the shell starts.
const HOME: &str = "/home";

/// The file a command name runs: a path as given, or the first
/// `<dir>/<name>.nxf` along PATH, then the working directory -- so a
/// program just compiled here runs by name. The `.nxf` is optional.
fn command_path(path: &str, cwd: &str, files: &Channel, program: &str) -> String {
    if program.contains('/') {
        return files::resolve(cwd, program);
    }
    let suffix = if program.to_ascii_lowercase().ends_with(".nxf") { "" } else { ".nxf" };
    let mut candidates: Vec<String> = path
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| format!("{}/{program}{suffix}", dir.trim_end_matches('/')))
        .collect();
    candidates.push(files::resolve(cwd, &format!("{program}{suffix}")));
    candidates.push(files::resolve(cwd, program));
    let found = candidates.iter().find(|candidate| files::exists(files, candidate)).cloned();
    found.unwrap_or_else(|| candidates.swap_remove(0))
}

/// Start a program, wait for it and return its exit status.
fn run_program(
    s: &mut Session,
    args: &[String],
    assignments: &[(String, String)],
    redirects: &[(RedirectKind, String)],
    background: bool,
) -> i32 {
    let name = args[0].as_str();
    let (program, arguments) = if name == "run" {
        let Some(program) = args.get(1) else {
            fail(&s.console, "usage: run <program> [args...]\n");
            return 2;
        };
        (program.as_str(), &args[2..])
    } else {
        (name, &args[1..])
    };
    let Some(files) = s.files.as_ref() else {
        fail(&s.console, "no filesystem connected\n");
        return 1;
    };
    let path = command_path(s.var("PATH").unwrap_or(COMMANDS), &s.cwd, files, program);
    let mut environment = s.environment();
    for (key, value) in assignments {
        environment.retain(|entry| entry.split_once('=').map(|(k, _)| k) != Some(key.as_str()));
        environment.push(format!("{key}={value}"));
    }
    let environment: Vec<&str> = environment.iter().map(String::as_str).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    if background {
        if !redirects.is_empty() {
            fail(&s.console, "A background program (&) writes to the screen; it cannot be redirected.\n");
            return 2;
        }
        let started = libnode::session::launch(
            &s.console,
            files,
            s.display.as_ref(),
            s.audio.as_ref(),
            s.network.as_ref(),
            &path,
            &arguments,
            &environment,
        );
        return match started {
            Ok(process) => {
                let number = s.jobs.iter().map(|job| job.0).max().unwrap_or(0) + 1;
                console_text(&s.console, &format!("[{number}] {}\n", args.join(" ")));
                println!("shell: background {path} as job {number}");
                s.jobs.push((number, args.join(" "), process));
                0
            }
            Err(libnode::Error::NotFound) if name != "run" && !name.contains('/') => {
                console_text(&s.console, &format!("\x1b[31mUnknown command: {program}.\x1b[0m  Type help or press Tab.\n"));
                127
            }
            Err(error) => {
                show_error(&s.console, program, error);
                if error == libnode::Error::NotFound { 127 } else { 126 }
            }
        };
    }
    let launched = if redirects.is_empty() {
        clear_interrupt(&s.console);
        libnode::session::launch(
            &s.console,
            files,
            s.display.as_ref(),
            s.audio.as_ref(),
            s.network.as_ref(),
            &path,
            &arguments,
            &environment,
        )
            .map(|process| {
                println!("shell: foreground {path}");
                wait_foreground(&s.console, &process);
                process
            })
    } else {
        redirect::run(
            &s.console,
            files,
            s.display.as_ref(),
            s.audio.as_ref(),
            s.network.as_ref(),
            &path,
            &arguments,
            &environment,
            redirects,
        )
    };
    match launched {
        Ok(process) => {
            println!("shell: completed {path}");
            process.handle().query().map(|info| info.exit_code as i32).unwrap_or(1)
        }
        Err(libnode::Error::NotFound) if name != "run" && !name.contains('/') => {
            console_text(
                &s.console,
                &format!("\x1b[31mUnknown command: {program}.\x1b[0m  Type help or press Tab.\n"),
            );
            127
        }
        Err(error) => {
            show_error(&s.console, program, error);
            if error == libnode::Error::NotFound { 127 } else { 126 }
        }
    }
}

fn command(s: &mut Session, args: &[String], depth: usize) {
    let name = args[0].as_str();
    let tail = &args[1..];
    match name {
        "font" => {
            let size = match tail.first().map(String::as_str) {
                Some("small") => 0u32,
                Some("normal") => 1,
                Some("large") => 2,
                _ => {
                    fail(&s.console,"Usage: font small | normal | large\nNormal is the default. Earlier output stays in scrollback.\n");
                    return;
                }
            };
            let result = s.console.call_with(
                Message::new(proto::CONSOLE_SET_FONT).with_payload(&size.to_le_bytes()),
                128,
                0,
            );
            match result {
                Ok(reply)
                    if !reply
                        .flags
                        .contains(libnode::abi::message::MessageFlags::ERROR) =>
                {
                    let geometry = proto::decode::<proto::ConsoleInfo>(&reply.payload);
                    if let Some(info) = geometry {
                        write_text(
                            &s.console,
                            &format!(
                                "Text size: {} ({} columns, {} lines).\n",
                                tail[0], info.cols, info.rows
                            ),
                        );
                    }
                }
                _ => fail(&s.console, "Could not change text size.\n"),
            }
        }
        "help" => help(&s.console, tail.first().map(String::as_str).unwrap_or("")),
        "echo" => write_text(&s.console, &format!("{}\n", tail.join(" "))),
        "pwd" => write_text(&s.console, &format!("{}\n", s.cwd)),
        "cd" => {
            let old = s.cwd.clone();
            let home = String::from(s.var("HOME").unwrap_or(HOME));
            let target = tail.first().map(String::as_str).unwrap_or(&home);
            let target = if target == "-" {
                s.previous.as_str()
            } else {
                target
            };
            if let Some(files) = s.files.as_ref() {
                files::change_dir(&s.console, files, &mut s.cwd, target);
                if old != s.cwd {
                    s.previous = old;
                }
            }
            // Programs start in the directory PWD names.
            let cwd = s.cwd.clone();
            s.set_var("PWD", &cwd, true);
        }
        "clear" => {
            let _ = s
                .console
                .call_with(Message::new(proto::CONSOLE_CLEAR), 64, 0);
        }
        "history" => {
            for (i, line) in s.history.iter().enumerate() {
                write_text(&s.console, &format!("{:>4}  {}\n", i + 1, line));
            }
        }
        "about" | "uptime" => write_text(
            &s.console,
            &format!(
                "NodeOS / x86-64 capability microkernel\nuptime: {} seconds\n",
                libnode::clock_ns() / 1_000_000_000
            ),
        ),
        "source" => {
            if depth >= 8 {
                fail(&s.console, "source: maximum nesting is 8\n");
                return;
            }
            let Some(path) = tail.first() else {
                fail(&s.console, "usage: source <file>\n");
                return;
            };
            if let Some(files) = s.files.as_ref() {
                match files::read_file(files, &files::resolve(&s.cwd, path), 65536) {
                    Ok(bytes) => match core::str::from_utf8(&bytes) {
                        Ok(text) => execute(s, text, depth + 1),
                        Err(_) => fail(&s.console, "source: file is not UTF-8 text\n"),
                    },
                    Err(error) => show_error(&s.console, "source", error),
                }
            }
        }
        "export" => {
            if tail.is_empty() {
                for var in s.vars.iter().filter(|v| v.exported) {
                    write_text(&s.console, &format!("export {}={}\n", var.name, var.value));
                }
            }
            for item in tail {
                let (name, value) = match item.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (item.as_str(), None),
                };
                if !valid_name(name) {
                    fail(&s.console, &format!("export: '{name}' is not a valid name\n"));
                    continue;
                }
                let value = value.map(String::from).or_else(|| s.var(name).map(String::from)).unwrap_or_default();
                s.set_var(name, &value, true);
            }
        }
        "unset" => s.vars.retain(|v| !tail.contains(&v.name)),
        "set" | "env" => {
            for var in s.vars.iter().filter(|v| name == "set" || v.exported) {
                write_text(&s.console, &format!("{}={}\n", var.name, var.value));
            }
        }
        "jobs" => {
            reap_jobs(s);
            if s.jobs.is_empty() {
                write_text(&s.console, "No background jobs.\n");
            }
            for (number, command, _) in &s.jobs {
                write_text(&s.console, &format!("[{number}] running  {command}\n"));
            }
        }
        "kill" => {
            // kill %N ends background job N, as the job table numbers it.
            // kill PID ends any process, by the id `top` and `ps` show: a
            // service, to see it restarted (process_kill_pid, DEBUG class).
            if let Some(pid) = tail.first().and_then(|t| t.parse::<u64>().ok()) {
                // SAFETY: scalar arguments.
                let status = unsafe { libnode::sys::syscall2(libnode::abi::Syscall::ProcessKillPid, pid, (-15i64) as u64) };
                match libnode::sys::ok(status) {
                    Ok(()) => {
                        println!("shell: killed pid {pid}");
                        reap_jobs(s);
                    }
                    Err(error) => show_error(&s.console, "kill", error),
                }
                return;
            }
            let number = tail.first().and_then(|t| t.strip_prefix('%')).and_then(|n| n.parse::<u32>().ok());
            let Some(number) = number else {
                fail(&s.console, "Usage: kill %N | kill PID\n");
                return;
            };
            match s.jobs.iter().find(|job| job.0 == number) {
                // -15: ended as if by SIGTERM, which liblx reports as such.
                Some((_, _, process)) => match process.kill(-15) {
                    Ok(()) => reap_jobs(s),
                    Err(error) => show_error(&s.console, "kill", error),
                },
                None => fail(&s.console, &format!("kill: no job %{number}\n")),
            }
        }
        "true" => {}
        "false" => FAILED.store(true, Ordering::Relaxed),
        _ => {
            if let Some(files) = s.files.as_ref() {
                if !valid_arguments(name, tail) {
                    fail(&s.console, &format!("Usage: {}\n", usage(name).unwrap_or(name)));
                    return;
                }
                if let Err(error) = files::command(&s.console, files, &s.cwd, name, tail) {
                    show_error(&s.console, name, error);
                }
            } else {
                fail(&s.console, "no filesystem connected\n");
            }
        }
    }
}
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}
fn usage(name: &str) -> Option<&'static str> {
    Some(match name {
        "ls" => "ls [-l] [directory]",
        "cat" => "cat <file>",
        "more" => "more <file>",
        "grep" => "grep <text> <file>",
        "cp" => "cp [-f] <source> <destination>",
        "mv" => "mv [-f] <source> <destination>",
        "head" => "head [-n lines] <file>",
        "tail" => "tail [-n lines] <file>",
        "wc" => "wc <file>...",
        "find" => "find [directory] [text]",
        "rmdir" => "rmdir <directory>",
        "export" => "export [NAME[=value]...]",
        "unset" => "unset NAME...",
        "set" => "set",
        "env" => "env",
        "write" => "write <file> <text>",
        "append" => "append <file> <text>",
        "touch" => "touch <file>",
        "mkdir" => "mkdir <directory>",
        "rm" => "rm [-r] <path>",
        "stat" => "stat <path>",
        "cd" => "cd [directory | -]",
        "source" => "source <file>",
        "run" => "run <program> [arguments...]",
        "font" => "font small | normal | large",
        "df" => "df",
        "snapshot" => "snapshot [name | -d name]",
        "rollback" => "rollback <snapshot>",
        "fstest" => "fstest",
        "pwd" => "pwd",
        "echo" => "echo [text...]",
        "clear" => "clear",
        "history" => "history",
        "jobs" => "jobs",
        "kill" => "kill %N | kill PID",
        "about" => "about",
        "uptime" => "uptime",
        _ => return None,
    })
}
fn valid_arguments(name: &str, args: &[String]) -> bool {
    let flag = |f: &str| args.first().is_some_and(|a| a == f);
    match name {
        "ls" => args.len() <= 1 + flag("-l") as usize,
        "df" | "fstest" => args.is_empty(),
        "snapshot" => args.len() == flag("-d") as usize + (!args.is_empty()) as usize,
        "cp" | "mv" => args.len() == 2 + flag("-f") as usize,
        "rm" => args.len() == 1 + flag("-r") as usize,
        "head" | "tail" => args.len() == if flag("-n") { 3 } else { 1 },
        "grep" => args.len() == 2,
        "find" => args.len() <= 2,
        "wc" => !args.is_empty(),
        "write" | "append" => !args.is_empty(),
        _ => args.len() == 1,
    }
}
fn show_error(console: &Channel, context: &str, error: libnode::Error) {
    use libnode::Error::*;
    let message = match error {
        NotFound => "No such file or directory.",
        AlreadyExists if context == "cp" => "Destination exists. Use cp -f to replace it.",
        AlreadyExists => "That name already exists.",
        InvalidArgument => "Invalid path or arguments.",
        AccessDenied | CapabilityDenied => "Permission denied.",
        NoSpace => "No space left.",
        NoMemory => "Not enough memory.",
        NotSupported => "This operation is not supported.",
        LimitExceeded => "Size or resource limit exceeded.",
        _ => error.message(),
    };
    write_text(console, &format!("\x1b[31m{context}: {message}\x1b[0m\n"));
}
fn help(console: &Channel, topic: &str) {
    let text=match topic{
        ""=>"\x1b[1mShell commands\x1b[0m\n\n\x1b[36mNavigate & read\x1b[0m\n  pwd, cd, ls       Find your way around\n  cat, more, grep   Read, page through and search files\n\n\x1b[36mWork with files\x1b[0m\n  write, append     Write text to disk\n  cp, mv, touch     Copy, move or create files\n  mkdir, rm, rmdir  Create folders or remove entries\n  head, tail, wc    Start, end and size of a file\n  find, stat, df    Search the tree; file and disk information\n  snapshot, rollback  Keep the whole disk as it is; go back to it\n\n\x1b[36mYour session\x1b[0m\n  history, clear    Recall commands or clear the screen\n  font large        Make text larger (small/normal/large)\n  source, run       Run a command file or an application\n  export, env, set  Variables passed to programs\n\n\x1b[2mTry: ls /system/commands   or   help cp\nMore help: keys, files, syntax, apps\x1b[0m\n",
        "keys"=>"\x1b[1mKeyboard shortcuts\x1b[0m\n\n  Left / Right          Move the cursor\n  Ctrl+Left / Right     Move by word\n  Home / End            Start / end of line\n  Up / Down             Command history\n  Delete / Ctrl+D       Delete the next character\n  Ctrl+U / K / W        Erase left / right / previous word\n  Ctrl+C / L            Cancel the line / clear the screen\n  Ctrl+C (program runs) Interrupt the program (SIGINT)\n  Tab                   Complete a command or path\n  Tab twice             Show matching completions\n  Shift+PgUp / PgDn     Browse scrollback\n  Meta+Q                Close a full-screen app\n  Meta / Scroll Lock    Switch full-screen sessions\n",
        "files"=>"\x1b[1mFiles\x1b[0m\n\n  ls [dir]                   List directory contents\n  more <file>                Read a page at a time (Space/Enter/q)\n  grep <text> <file>          Find matching lines\n  cp [-f] <source> <dest>     Copy; -f allows replacement\n  write <file> <text>        Replace file contents\n  append <file> <text>       Add text to a file\n  touch <file>               Create a file if missing\n  mkdir <dir> / rm <path>    Create a folder / remove an entry\n  stat <path> / df          Inspect a file / disk usage\n  ls -l [dir]                Exact sizes, one entry per line\n  mv [-f] <source> <dest>     Move a file (copy, then delete)\n  head/tail [-n N] <file>     First / last lines (10 by default)\n  wc <file>...               Lines, words and bytes\n  find [dir] [text]          Paths below dir whose name contains text\n  rmdir <dir> / rm -r <path> Remove an empty folder / a whole tree\n\nPaths can be relative. Use .. for the parent folder.\nNew FAT filenames use 8.3 names, such as NOTES.TXT.\n",
        "syntax"=>"\x1b[1mQuotes and command files\x1b[0m\n\nSingle/double quotes keep spaces in an argument.\nInside double quotes, \\n starts a new line and \\t adds a tab.\nSemicolons or newlines separate commands; # starts a comment.\nsource <file> reads UTF-8 commands (64 KiB, 8 nested files).\n\n\x1b[36mVariables\x1b[0m\n  NAME=value sets a variable; $NAME or ${NAME} uses it.\n  export NAME passes it to programs; NAME=value prog sets it for one.\n  $? is the last exit status; env and set list variables.\n\n        \x1b[36mChaining, pipes and redirection\x1b[0m\n  a && b runs b if a succeeded; a || b if it failed.\n  a | b passes a's output to b; pipelines support cat, grep, head, tail and wc.\n  cmd > file replaces file with the output, >> appends to it.\n  prog & runs it in the background; jobs lists them, kill %N ends one (kill PID any process).\n  prog < file gives a program its input lines from file.\n\n\x1b[36mExamples\x1b[0m\n  write notes.txt \"one\\ntwo\\n\"\n  cp notes.txt backup.txt; grep two backup.txt\n  echo \"hello world\" | grep world | wc\n  cd /system/docs; more layout.md\n  ls -l /system/commands > list.txt && wc list.txt\n  cc examples/hello.c\n",
        "apps"=>"\x1b[1mApplications\x1b[0m\n\n  sysinfo             System report\n  tree                Directory tree\n  bench               Memory / scheduler benchmark\n  edit notes.txt      Text editor (Ctrl+S saves, Ctrl+Q exits)\n  cc examples/hello.c Compile and run C\n  doom                Play Doom, if an IWAD is installed\n  video [file...]     Video player for .BAP files (H for keys)\n\nPrograms run by name from PATH (/system/commands). The shell waits for them.\nYour files are in /home, where the shell starts; see /system/docs/layout.md.\nMeta+Q closes the foreground full-screen application.\n",
        _=>{
            if let Some(usage)=usage(topic){write_text(console,&format!("\x1b[1m{topic}\x1b[0m\n\n  {usage}\n\n"));
                let detail=match topic{"cp"=>"Copies file contents. An existing destination is protected unless -f is used.\nExample: cp /NOTES.TXT /BACKUP.TXT\n","grep"=>"Searches literal text and prints matching lines with their line numbers.\nExample: grep \"hello world\" /NOTES.TXT\n","font"=>"Changes text size while retaining output in scrollback.\nExample: font large\n","write"|"append"=>"Quote text containing spaces or newlines.\nExample: write /NOTES.TXT \"hello\\n\"\n","snapshot"|"rollback"=>"snapshot NAME keeps the whole disk as it is now; it costs nothing until files change.\nsnapshot lists them, snapshot -d NAME forgets one, rollback NAME goes back to one (changes since are lost).\n","cd"=>"With no argument, returns to /. Use cd - to return to the previous folder.\n","more"=>"Space moves a page, Enter moves one line, q exits.\n",_=>"See help files, help syntax or help keys for examples.\n"};write_text(console,detail);return;
            }
            write_text(console,&format!("No help for '{topic}'. Try help for a list of topics.\n"));return;
        }
    };
    write_text(console, text);
}

/// SIGINT, as an interrupt bit: bit `n` is signal `n` for liblx.
const SIGINT_BIT: u64 = 1 << 2;

/// Forget a Ctrl+C pressed while no program was in the foreground.
pub(crate) fn clear_interrupt(console: &Channel) {
    let _ = console.handle().signal(0, proto::CONSOLE_INTERRUPT_SIGNAL, false);
}

/// If Ctrl+C was pressed, interrupt `process` with SIGINT. A NodeOS program
/// with no signal handling ends; a Linux program runs its handler or ends.
pub(crate) fn forward_interrupt(console: &Channel, process: &Process, observed: u32) {
    if observed & proto::CONSOLE_INTERRUPT_SIGNAL != 0 {
        clear_interrupt(console);
        println!("shell: Ctrl+C: interrupting the foreground program");
        let _ = process.interrupt(SIGINT_BIT);
    }
}

/// Wait for a foreground program to end, passing Ctrl+C on to it.
fn wait_foreground(console: &Channel, process: &Process) {
    loop {
        let mut items = [
            WaitItem { handle: process.handle().raw(), wanted: Signals::PROCESS_TERMINATED.0, observed: 0, _reserved: 0 },
            WaitItem { handle: console.handle().raw(), wanted: proto::CONSOLE_INTERRUPT_SIGNAL, observed: 0, _reserved: 0 },
        ];
        if libnode::wait(&mut items, 0).is_err() || items[0].observed & Signals::PROCESS_TERMINATED.0 != 0 {
            return;
        }
        forward_interrupt(console, process, items[1].observed);
    }
}
