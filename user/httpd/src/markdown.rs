//! Just enough Markdown for the docs in this tree: headings, paragraphs,
//! fenced code, lists, tables, block quotes, rules, and inline code,
//! emphasis and links. Everything else passes through as text.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// HTML-escape text.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// A complete page around `body`.
pub fn wrap(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>{} - NodeOS</title>\n<style>\
body{{max-width:52rem;margin:2rem auto;padding:0 1rem;font:16px/1.5 system-ui,sans-serif;color:#222}}\
pre{{background:#f4f4f4;padding:.75rem;overflow:auto}}code{{background:#f4f4f4;padding:0 .2rem}}\
pre code{{padding:0}}table{{border-collapse:collapse}}td,th{{border:1px solid #ccc;padding:.2rem .5rem}}\
blockquote{{border-left:3px solid #ccc;margin-left:0;padding-left:1rem;color:#555}}\
</style></head><body>\n<p><a href=\"/\">NodeOS documentation</a></p>\n{}</body></html>\n",
        escape(title),
        body
    )
}

/// Render a Markdown document as a page.
pub fn page(path: &str, text: &str) -> String {
    wrap(path, &render(text))
}

fn render(text: &str) -> String {
    let mut out = String::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    let mut paragraph: Vec<&str> = Vec::new();
    let flush = |paragraph: &mut Vec<&str>, out: &mut String| {
        if !paragraph.is_empty() {
            out.push_str("<p>");
            out.push_str(&inline(&paragraph.join(" ")));
            out.push_str("</p>\n");
            paragraph.clear();
        }
    };
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            flush(&mut paragraph, &mut out);
            out.push_str("<pre><code>");
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                out.push_str(&escape(lines[i]));
                out.push('\n');
                i += 1;
            }
            out.push_str("</code></pre>\n");
            i += 1;
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut paragraph, &mut out);
            i += 1;
            continue;
        }
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            flush(&mut paragraph, &mut out);
            out.push_str(&format!("<h{hashes}>{}</h{hashes}>\n", inline(trimmed[hashes..].trim())));
            i += 1;
            continue;
        }
        if trimmed == "---" || trimmed == "***" {
            flush(&mut paragraph, &mut out);
            out.push_str("<hr>\n");
            i += 1;
            continue;
        }
        if trimmed.starts_with('|') {
            flush(&mut paragraph, &mut out);
            out.push_str("<table>\n");
            let mut first = true;
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                let row = lines[i].trim().trim_matches('|');
                let cells: Vec<&str> = split_cells(row);
                let separator = cells.iter().all(|c| c.trim().chars().all(|ch| ch == '-' || ch == ':') && !c.trim().is_empty());
                if !separator {
                    let tag = if first { "th" } else { "td" };
                    out.push_str("<tr>");
                    for cell in cells {
                        out.push_str(&format!("<{tag}>{}</{tag}>", inline(cell.trim())));
                    }
                    out.push_str("</tr>\n");
                    first = false;
                }
                i += 1;
            }
            out.push_str("</table>\n");
            continue;
        }
        if trimmed.starts_with("> ") || trimmed == ">" {
            flush(&mut paragraph, &mut out);
            let mut quoted = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                quoted.push(lines[i].trim_start().trim_start_matches('>').trim());
                i += 1;
            }
            out.push_str(&format!("<blockquote>{}</blockquote>\n", render(&quoted.join("\n"))));
            continue;
        }
        if let Some(ordered) = list_item(trimmed) {
            flush(&mut paragraph, &mut out);
            let tag = if ordered { "ol" } else { "ul" };
            out.push_str(&format!("<{tag}>\n"));
            let indent = line.len() - trimmed.len();
            let mut item = String::new();
            while i < lines.len() {
                let current = lines[i];
                let current_trimmed = current.trim_start();
                let current_indent = current.len() - current_trimmed.len();
                if current_trimmed.is_empty() {
                    // A blank line ends the list unless the next line goes on with it.
                    let continues = lines.get(i + 1).is_some_and(|next| {
                        let next_trimmed = next.trim_start();
                        list_item(next_trimmed).is_some() || next.len() - next_trimmed.len() > indent
                    });
                    if !continues {
                        break;
                    }
                    i += 1;
                    continue;
                }
                if current_indent == indent && list_item(current_trimmed).is_some() {
                    if !item.is_empty() {
                        out.push_str(&format!("<li>{}</li>\n", inline(item.trim())));
                    }
                    item = String::from(strip_marker(current_trimmed));
                } else if current_indent > indent {
                    item.push(' ');
                    item.push_str(current_trimmed);
                } else {
                    break;
                }
                i += 1;
            }
            if !item.is_empty() {
                out.push_str(&format!("<li>{}</li>\n", inline(item.trim())));
            }
            out.push_str(&format!("</{tag}>\n"));
            continue;
        }
        paragraph.push(trimmed);
        i += 1;
    }
    flush(&mut paragraph, &mut out);
    out
}

/// Table cells, splitting on `|` outside code spans and escapes.
fn split_cells(row: &str) -> Vec<&str> {
    let mut cells = Vec::new();
    let bytes = row.as_bytes();
    let (mut start, mut in_code, mut i) = (0, false, 0);
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'`' => in_code = !in_code,
            b'|' if !in_code => {
                cells.push(&row[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    cells.push(&row[start..]);
    cells
}

/// `Some(ordered)` if the line starts a list item.
fn list_item(line: &str) -> Option<bool> {
    if line.starts_with("* ") || line.starts_with("- ") || line.starts_with("+ ") {
        return Some(false);
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    (digits > 0 && line[digits..].starts_with(". ")).then_some(true)
}

fn strip_marker(line: &str) -> &str {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 { &line[digits + 2..] } else { &line[2..] }
}

/// Inline markup: code spans first (their contents stay literal), then
/// links, bold and italics, on escaped text.
fn inline(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        out.push_str(&spans(&rest[..start]));
        let after = &rest[start + 1..];
        match after.find('`') {
            Some(end) => {
                out.push_str(&format!("<code>{}</code>", escape(&after[..end])));
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&spans(&rest[start..]));
                rest = "";
            }
        }
    }
    out.push_str(&spans(rest));
    out
}

fn spans(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    // Links: [label](target). A relative `.md` target stays relative, so the
    // links between documents work as they do on GitHub.
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find("](").map(|at| open + at) else { break };
        let Some(end) = rest[close..].find(')').map(|at| close + at) else { break };
        out.push_str(&emphasis(&escape(&rest[..open])));
        let label = &rest[open + 1..close];
        let mut target = &rest[close + 2..end];
        if let Some(stripped) = target.strip_prefix("docs/") {
            target = stripped;
        }
        out.push_str(&format!("<a href=\"{}\">{}</a>", escape(target), emphasis(&escape(label))));
        rest = &rest[end + 1..];
    }
    out.push_str(&emphasis(&escape(rest)));
    out
}

fn emphasis(text: &str) -> String {
    let bold = toggle(text, "**", "strong");
    toggle(&bold, "*", "em")
}

/// Replace paired `marker`s with `<tag>`/`</tag>`; an unpaired one stays.
fn toggle(text: &str, marker: &str, tag: &str) -> String {
    let pieces: Vec<&str> = text.split(marker).collect();
    if pieces.len() < 3 {
        return String::from(text);
    }
    let mut out = String::new();
    let pairs = (pieces.len() - 1) / 2 * 2;
    for (index, piece) in pieces.iter().enumerate() {
        out.push_str(piece);
        if index < pieces.len() - 1 {
            if index < pairs {
                out.push_str(if index % 2 == 0 { "<" } else { "</" });
                out.push_str(tag);
                out.push('>');
            } else {
                out.push_str(marker);
            }
        }
    }
    out
}
