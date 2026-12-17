//! Linux `errno` values, and the mapping from NodeOS errors onto them.

use nodeos_abi::Error;

pub const ENOENT: i64 = 2;
pub const ENXIO: i64 = 6;
pub const EISCONN: i64 = 106;
pub const ESRCH: i64 = 3;
pub const EINTR: i64 = 4;
pub const EAGAIN: i64 = 11;
pub const EADDRINUSE: i64 = 98;
pub const EIO: i64 = 5;
pub const EBADF: i64 = 9;
pub const ENOMEM: i64 = 12;
pub const EACCES: i64 = 13;
pub const EFAULT: i64 = 14;
pub const EEXIST: i64 = 17;
pub const ENOTDIR: i64 = 20;
pub const EISDIR: i64 = 21;
pub const EINVAL: i64 = 22;
pub const EMFILE: i64 = 24;
pub const ENOTTY: i64 = 25;
pub const ENOSPC: i64 = 28;
pub const ESPIPE: i64 = 29;
pub const EPIPE: i64 = 32;
pub const ERANGE: i64 = 34;
pub const ENOSYS: i64 = 38;
pub const EDESTADDRREQ: i64 = 89;
pub const EPROTOTYPE: i64 = 91;
pub const ENOPROTOOPT: i64 = 92;
pub const EOPNOTSUPP: i64 = 95;
pub const EAFNOSUPPORT: i64 = 97;
pub const ENETUNREACH: i64 = 101;
pub const ECONNRESET: i64 = 104;
pub const ENOTCONN: i64 = 107;
pub const ETIMEDOUT: i64 = 110;
pub const ECONNREFUSED: i64 = 111;
pub const EINPROGRESS: i64 = 115;
pub const ENAMETOOLONG: i64 = 36;

/// The `errno` a Linux program expects for a NodeOS failure.
pub fn from_error(error: Error) -> i64 {
    match error {
        Error::NotFound => ENOENT,
        Error::AlreadyExists => EEXIST,
        Error::NoMemory => ENOMEM,
        Error::NoSpace => ENOSPC,
        Error::InvalidArgument => EINVAL,
        Error::BadHandle => EBADF,
        Error::AccessDenied | Error::CapabilityDenied | Error::WouldEscalate => EACCES,
        Error::BadAddress => EFAULT,
        Error::PeerClosed => EPIPE,
        Error::NoSyscall | Error::NotSupported => ENOSYS,
        // A blocking call a signal ended (the kernel's interrupt), or a
        // console read Ctrl+C abandoned.
        Error::Interrupted | Error::Cancelled => EINTR,
        _ => EIO,
    }
}
