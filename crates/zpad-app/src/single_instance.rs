//! One running ZPad per data directory.
//!
//! Linux/Unix use a Unix-domain socket: a later launch sends its absolute
//! paths to the running process and exits. macOS and Windows fall back to
//! no single-instance handling for now; the caller treats `None` as usual.

use async_channel::{Receiver, Sender, unbounded};
use std::io::{Read, Write};
use std::path::Path;

const SOCKET: &str = "single-instance.sock";

/// Returns a receiver of later launches' paths, or exits the process when
/// another instance is already running (after handing it the arguments).
pub fn acquire(data_dir: &Path, args: &[String]) -> Option<Receiver<Vec<String>>> {
    #[cfg(unix)]
    {
        unix_acquire(data_dir, args)
    }
    #[cfg(not(unix))]
    {
        let _ = (data_dir, args);
        None
    }
}

#[cfg(unix)]
fn unix_acquire(data_dir: &Path, args: &[String]) -> Option<Receiver<Vec<String>>> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    let socket = data_dir.join(SOCKET);
    if let Ok(mut stream) = UnixStream::connect(&socket) {
        let _ = stream.write_all(args.join("\0").as_bytes());
        std::process::exit(0);
    }
    // A socket left by a crashed process cannot be connected to; replace it.
    let _ = std::fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(_) => {
            // Another process won the race: try once more to hand over.
            if let Ok(mut stream) = UnixStream::connect(&socket) {
                let _ = stream.write_all(args.join("\0").as_bytes());
                std::process::exit(0);
            }
            return None;
        }
    };
    let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
    let (tx, rx) = unbounded();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut data = String::new();
            if stream.read_to_string(&mut data).is_err() {
                continue;
            }
            let paths = data
                .split('\0')
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if tx.send_blocking(paths).is_err() {
                break;
            }
        }
    });
    Some(rx)
}

#[allow(dead_code)]
fn _sender_type(_: Sender<Vec<String>>) {}

/// Absolute arguments for the running instance, filtering flags.
pub fn forwarded_args(args: impl Iterator<Item = String>) -> Vec<String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    args.filter(|arg| !arg.is_empty() && !arg.starts_with('-'))
        .map(|arg| {
            // Keep the `+line` cursor argument for the receiving instance;
            // turning it into an absolute path would lose its meaning.
            if arg
                .strip_prefix('+')
                .is_some_and(|line| !line.is_empty() && line.chars().all(|ch| ch.is_ascii_digit()))
                || arg.starts_with("file://")
            {
                return arg;
            }
            let path = Path::new(&arg);
            if path.is_absolute() {
                arg
            } else {
                cwd.join(path).display().to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_args_keep_lines_and_file_urls() {
        let args = forwarded_args(
            ["+12", "file:///tmp/a%20b.md", "rel.txt", "folder"]
                .into_iter()
                .map(str::to_string),
        );
        assert_eq!(args.len(), 4);
        assert_eq!(args[0], "+12");
        assert_eq!(args[1], "file:///tmp/a%20b.md");
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(Path::new(&args[2]), cwd.join("rel.txt"));
        assert_eq!(Path::new(&args[3]), cwd.join("folder"));
    }
}
