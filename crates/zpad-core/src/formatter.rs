//! Runs a configured external formatter with stdin/stdout.
//!
//! A formatter is just an argv vector from settings (not a plugin system):
//! the current text goes to stdin and the formatted text is read from stdout.
//! Commands get a bounded deadline and are killed if they do not finish.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use wait_timeout::ChildExt;

use crate::settings::Settings;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Maps a path extension to the language id used by the default formatter
/// table. The app normally has a resolved Monaco language id; this fallback
/// keeps formatting available while the bundled language registry is still
/// loading or for documents without an explicit language.
pub fn language_id_for_path(path: &Path) -> Option<&'static str> {
    let name = path.file_name().and_then(|name| name.to_str())?;
    if matches!(name, "Makefile" | "makefile" | "GNUmakefile") {
        return Some("makefile");
    }
    if matches!(name, "Dockerfile" | "Containerfile") {
        return Some("dockerfile");
    }
    if name == "CMakeLists.txt" {
        return Some("cmake");
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let id = match ext.as_str() {
        "rs" => "rust",
        "go" => "go",
        "py" | "pyi" | "pyw" => "python",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "swift" => "swift",
        "dart" => "dart",
        "cs" => "csharp",
        "rb" => "ruby",
        "lua" => "lua",
        "php" => "php",
        "sh" | "bash" | "zsh" | "fish" | "ksh" => "shell",
        "sql" => "sql",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "json" | "jsonc" | "json5" => "json",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "md" | "markdown" | "mdown" | "mkd" => "markdown",
        "html" | "htm" | "xhtml" => "html",
        "css" => "css",
        "xml" | "xsd" | "xsl" | "xslt" | "svg" => "xml",
        "ini" | "cfg" | "conf" | "properties" => "ini",
        "zig" => "zig",
        "nix" => "nix",
        "proto" => "protobuf",
        "graphql" | "gql" => "graphql",
        "tf" | "hcl" => "hcl",
        "dockerfile" => "dockerfile",
        _ => return None,
    };
    Some(id)
}

/// Resolves the argv for `language` from the current settings.
pub fn command_for_language(settings: &Settings, language: Option<&str>) -> Option<Vec<String>> {
    let id = language?.trim().to_ascii_lowercase();
    settings
        .formatters
        .get(&id)
        .filter(|argv| {
            argv.first()
                .is_some_and(|command| !command.trim().is_empty())
        })
        .cloned()
}

pub fn command_for_path(
    settings: &Settings,
    language: Option<&str>,
    path: Option<&Path>,
) -> Option<(String, Vec<String>)> {
    if let Some(language) = language
        && let Some(argv) = command_for_language(settings, Some(language))
    {
        return Some((language.to_ascii_lowercase(), argv));
    }
    let path = path?;
    let id = language_id_for_path(path)?;
    command_for_language(settings, Some(id)).map(|argv| (id.to_string(), argv))
}

fn substitute(arg: &str, path: Option<&Path>) -> String {
    let path_text = path
        .and_then(|path| {
            std::path::absolute(path)
                .ok()
                .or_else(|| Some(path.to_path_buf()))
        })
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let name_text = path
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    arg.replace("{path}", &path_text)
        .replace("{name}", &name_text)
}

/// Runs `args[0]` with stdin `text` and returns stdout as UTF-8.
pub fn run_with_timeout(
    args: &[String],
    text: &str,
    path: Option<&Path>,
    timeout: Duration,
) -> Result<String, String> {
    let Some((program, rest)) = args.split_first() else {
        return Err("No formatter command configured".into());
    };
    let resolved: Vec<String> = rest.iter().map(|arg| substitute(arg, path)).collect();
    let mut command = Command::new(program);
    command
        .args(&resolved)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("cannot start {program}: {err}"))?;
    let mut stdin = child.stdin.take();
    let input = text.to_string();
    let writer = thread::spawn(move || {
        if let Some(stdin) = stdin.as_mut() {
            let _ = stdin.write_all(input.as_bytes());
        }
    });
    let mut stdout = child.stdout.take();
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        if let Some(stdout) = stdout.as_mut() {
            let _ = stdout.read_to_end(&mut output);
        }
        output
    });
    let mut stderr = child.stderr.take();
    let err_reader = thread::spawn(move || {
        let mut output = Vec::new();
        if let Some(stderr) = stderr.as_mut() {
            let _ = stderr.read_to_end(&mut output);
        }
        output
    });
    let status = match child.wait_timeout(timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            kill_formatter(&mut child);
            let _ = writer.join();
            let _ = reader.join();
            let _ = err_reader.join();
            return Err(format!(
                "{program} timed out after {}s",
                timeout.as_secs().max(1)
            ));
        }
        Err(err) => {
            kill_formatter(&mut child);
            let _ = writer.join();
            let _ = reader.join();
            let _ = err_reader.join();
            return Err(format!("waiting for {program} failed: {err}"));
        }
    };
    let _ = writer.join();
    let output = reader.join().unwrap_or_default();
    let errors = err_reader.join().unwrap_or_default();
    if !status.success() {
        let message = String::from_utf8_lossy(&errors);
        let message = message.trim();
        let message = if message.len() > 400 {
            let mut end = 400;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}…", &message[..end])
        } else {
            message.to_string()
        };
        return Err(if message.is_empty() {
            format!("{program} exited with {status}")
        } else {
            format!("{program} failed ({status}): {message}")
        });
    }
    String::from_utf8(output).map_err(|_| format!("{program} produced non-UTF-8 output"))
}

fn kill_formatter(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        // The formatter is started as its own process group, so shell
        // wrappers cannot leave grandchildren holding stdout open.
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Splits a command line into argv, supporting single/double quotes and
/// backslash escapes. No shell expansion is performed.
pub fn parse_command_line(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    let mut started = false;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    started = true;
                }
            }
            c if c.is_whitespace() => {
                if started || !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quote in formatter command".into());
    }
    if started || !current.is_empty() {
        args.push(current);
    }
    if args.is_empty() {
        return Err("formatter command is empty".into());
    }
    Ok(args)
}

pub fn format_command_line(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if arg.is_empty()
                || arg
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\'')
            {
                format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn run(args: &[String], text: &str, path: Option<&Path>) -> Result<String, String> {
    run_with_timeout(args, text, path, DEFAULT_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn transforms_stdin_through_stdout() {
        let args = sh("tr a-z A-Z");
        let out = run_with_timeout(&args, "hello\n", None, Duration::from_secs(2)).unwrap();
        assert_eq!(out, "HELLO\n");
    }

    #[test]
    fn substitutes_path_placeholders() {
        let mut args = sh("printf '%s' \"$0\"");
        args.push("{name}".into());
        let out = run_with_timeout(
            &args,
            "",
            Some(Path::new("/tmp/demo/example.json")),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(out, "example.json");
    }

    #[test]
    fn reports_failure_status_and_stderr() {
        let args = sh("echo bad input >&2; exit 3");
        let err = run_with_timeout(&args, "x", None, Duration::from_secs(2)).unwrap_err();
        assert!(err.contains("bad input"), "{err}");
        assert!(err.contains("3"), "{err}");
    }

    #[test]
    fn kills_a_hanging_formatter() {
        let args = sh("sleep 5");
        let started = std::time::Instant::now();
        let err = run_with_timeout(&args, "x", None, Duration::from_millis(100)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn resolves_default_formatter_by_language_or_extension() {
        let settings = Settings::default();
        let (id, argv) = command_for_path(&settings, Some("rust"), None).unwrap();
        assert_eq!(id, "rust");
        assert_eq!(argv[0], "rustfmt");
        let (id, argv) =
            command_for_path(&settings, None, Some(Path::new("/tmp/main.rs"))).unwrap();
        assert_eq!(id, "rust");
        assert_eq!(argv[0], "rustfmt");
        assert!(command_for_path(&settings, Some("plaintext"), None).is_none());
    }

    #[test]
    fn parses_quoted_command_lines() {
        assert_eq!(
            parse_command_line("prettier --stdin-filepath \"{path}\" --x='a b'").unwrap(),
            vec![
                "prettier".to_string(),
                "--stdin-filepath".to_string(),
                "{path}".to_string(),
                "--x=a b".to_string()
            ]
        );
        assert!(parse_command_line("   ").is_err());
        assert!(parse_command_line("echo 'unterminated").is_err());
        let argv = vec!["my cmd".to_string(), "a b".to_string(), "plain".to_string()];
        let line = format_command_line(&argv);
        assert_eq!(parse_command_line(&line).unwrap(), argv);
    }
}
