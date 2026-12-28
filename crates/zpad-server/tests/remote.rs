//! 后端端到端测试：服务进程直接作为子进程运行，或者经本机 `sh` 走部署流程；
//! 真实的 `ssh` 连接测试需要环境变量 `ZPAD_TEST_SSH_TARGET`、`ZPAD_TEST_SSH_KEY` 与
//! `ZPAD_TEST_SSH_DIR`（目标主机上可写的目录）。

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use zpad_remote::askpass::{AskpassHost, AskpassKind, AskpassPrompt, configure_command};
use zpad_remote::deploy::{Abort, ConnectError, Deploy, ServerProgram, Stage, SshOptions};
use zpad_remote::types::{ExecRequest, OutputSource, SearchRequest};
use zpad_remote::{Connection, Target};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("zpad-remote-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

fn spawn_server() -> Connection {
    let server = Command::new(env!("CARGO_BIN_EXE_zpad-server"));
    Connection::spawn(server).expect("spawn zpad-server")
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn files_read_list_write_and_manage_through_connection() {
    let dir = Scratch::new("files");
    let conn = spawn_server();
    assert_eq!(conn.host_info().system, std::env::consts::OS);

    std::fs::write(dir.join("hello.txt"), "héllo\nworld\n").unwrap();
    std::fs::create_dir(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/deep.txt"), "deep").unwrap();
    let big: Vec<u8> = (0..2_500_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.join("big.bin"), &big).unwrap();
    std::os::unix::fs::symlink("hello.txt", dir.join("link")).unwrap();

    let root = path_str(&dir);
    let meta = conn.stat(&root, true).unwrap();
    assert!(meta.is_dir());
    let file = conn.stat(&format!("{root}/hello.txt"), true).unwrap();
    assert!(file.is_file());
    assert_eq!(file.size, "héllo\nworld\n".len() as u64);
    let link = conn.stat(&format!("{root}/link"), false).unwrap();
    assert!(link.is_symlink());
    assert_eq!(conn.stat(&format!("{root}/missing"), true).unwrap_err().code, zpad_remote::wire::err::NOT_FOUND);

    let mut entries: Vec<String> = conn
        .read_dir(&root)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    entries.sort();
    assert_eq!(entries, vec!["big.bin", "hello.txt", "link", "sub"]);

    let (bytes, meta) = conn.read_file(&format!("{root}/big.bin"), 16 << 20, None).unwrap();
    assert_eq!(bytes, big);
    assert_eq!(meta.size, big.len() as u64);
    let (data, eof) = conn.read_range(&format!("{root}/hello.txt"), 0, 1024).unwrap();
    assert!(eof);
    assert_eq!(&data, "héllo\nworld\n".as_bytes());
    assert!(conn.read_file(&format!("{root}/hello.txt"), 2, None).unwrap_err().is_too_large());

    // 原子保存与冲突检测。
    let target = format!("{root}/hello.txt");
    let before = conn.stat(&target, true).unwrap();
    let saved = conn
        .write_file(&target, b"changed\n", Some((before.mtime_ns, before.size)), false)
        .unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("hello.txt")).unwrap(), "changed\n");
    assert_eq!(saved.size, 8);
    // 期望信息过期时拒绝覆盖。
    let conflict = conn
        .write_file(&target, b"stale", Some((before.mtime_ns, before.size)), false)
        .unwrap_err();
    assert!(conflict.is_conflict());
    assert_eq!(std::fs::read_to_string(dir.join("hello.txt")).unwrap(), "changed\n");
    // 强制覆盖成功。
    conn.write_file(&target, b"forced", Some((before.mtime_ns, before.size)), true)
        .unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("hello.txt")).unwrap(), "forced");
    // 新文件可以创建；覆盖文件夹失败。
    conn.write_file(&format!("{root}/new.txt"), b"new", None, false).unwrap();
    assert!(conn.create_new(&format!("{root}/new.txt"), b"again").unwrap_err().is_already_exists());
    assert_eq!(conn.create_new(&format!("{root}/second.txt"), b"two").unwrap().size, 3);
    assert!(conn.write_file(&root, b"x", None, true).unwrap_err().code == zpad_remote::wire::err::IS_A_DIRECTORY);

    // 创建目录、改名、复制、删除。
    conn.create_dir(&format!("{root}/a/b"), true).unwrap();
    assert!(dir.join("a/b").is_dir());
    assert!(conn.create_dir(&format!("{root}/a/b"), false).unwrap_err().is_already_exists());
    conn.rename(&format!("{root}/new.txt"), &format!("{root}/a/new.txt"), false)
        .unwrap();
    assert!(!dir.join("new.txt").exists() && dir.join("a/new.txt").exists());
    std::fs::write(dir.join("blocker"), "x").unwrap();
    assert!(conn.rename(&format!("{root}/second.txt"), &format!("{root}/blocker"), false).is_err());
    conn.rename(&format!("{root}/second.txt"), &format!("{root}/blocker"), true)
        .unwrap();
    let copied = conn.copy(&format!("{root}/sub"), &format!("{root}/sub2")).unwrap();
    assert_eq!(copied, 4);
    assert_eq!(std::fs::read_to_string(dir.join("sub2/deep.txt")).unwrap(), "deep");
    assert!(conn.copy(&format!("{root}/sub"), &format!("{root}/sub2")).is_err());
    conn.remove_file(&format!("{root}/blocker")).unwrap();
    assert!(conn.remove_file(&format!("{root}/sub")).is_err());
    conn.remove_all(&format!("{root}/sub2")).unwrap();
    assert!(!dir.join("sub2").exists());
    conn.ping().unwrap();
}

#[test]
fn search_and_list_respect_filters_and_limits() {
    let dir = Scratch::new("search");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join(".hidden")).unwrap();
    std::fs::create_dir_all(dir.join("node_modules")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {\n    let needle = 1;\n}\n").unwrap();
    std::fs::write(dir.join("src/other.txt"), "needle needle\n").unwrap();
    std::fs::write(dir.join("src/skip.png"), "needle").unwrap();
    std::fs::write(dir.join(".hidden/secret.rs"), "needle").unwrap();
    std::fs::write(dir.join("node_modules/mod.js"), "needle").unwrap();
    std::fs::write(dir.join("ignored.log"), "needle").unwrap();
    std::fs::write(dir.join(".gitignore"), "ignored.log\n").unwrap();
    std::fs::write(dir.join("binary.dat"), [0u8, 1, 2, 3, b'n', b'e']).unwrap();

    let conn = spawn_server();
    let root = path_str(&dir);
    let request = SearchRequest {
        root: root.clone(),
        query: "needle".into(),
        case_sensitive: true,
        whole_word: false,
        regex: false,
        show_hidden: false,
        include: vec![],
        exclude: vec![],
        max_total: 2000,
        max_per_file: 200,
        max_file_bytes: 16 << 20,
    };
    let mut hits = Vec::new();
    let outcome = conn
        .search(&request, None, |hit| hits.push(hit))
        .expect("search");
    assert_eq!(outcome.scanned, 3, "{outcome:?}");
    assert_eq!(outcome.skipped, 1, "{outcome:?}");
    assert_eq!(hits.len(), 3, "{hits:?}");
    assert_eq!(hits[0].path, format!("{root}/src/main.rs"));
    assert_eq!(hits[0].line, 1);
    assert_eq!(hits[0].column, 8);
    assert!(hits[0].preview.contains("let needle = 1"));
    assert_eq!(hits[2].path, format!("{root}/src/other.txt"));
    assert_eq!(hits[2].line, 0);
    assert_eq!(hits[2].column, 7);

    // 包含/排除过滤。
    let filtered = SearchRequest {
        include: vec!["*.txt".into()],
        exclude: vec!["other*".into()],
        ..request.clone()
    };
    let mut hits = Vec::new();
    conn.search(&filtered, None, |hit| hits.push(hit)).unwrap();
    assert!(hits.is_empty());

    // 正则与大小写选项。
    let regex = SearchRequest {
        query: "n[e]+dle".into(),
        regex: true,
        max_total: 2,
        ..request.clone()
    };
    let mut hits = Vec::new();
    let outcome = conn.search(&regex, None, |hit| hits.push(hit)).unwrap();
    assert_eq!(hits.len(), 2);
    assert!(outcome.truncated);

    // 取消。
    let cancel = AtomicBool::new(true);
    let err = conn.search(&request, Some(&cancel), |_| {}).unwrap_err();
    assert!(err.is_cancelled());

    // 列出文件。
    let (files, truncated) = conn.list_files(&root, false, 100, None).unwrap();
    assert!(!truncated);
    assert!(files.iter().any(|path| path.ends_with("src/main.rs")));
    assert!(!files.iter().any(|path| path.contains(".hidden")));
    assert!(!files.iter().any(|path| path.contains("node_modules")));
    assert!(!files.iter().any(|path| path.ends_with("ignored.log")));
    assert!(!files.iter().any(|path| path.ends_with(".png")));
    let (files, truncated) = conn.list_files(&root, true, 1, None).unwrap();
    assert_eq!(files.len(), 1);
    assert!(truncated);
}

#[test]
fn exec_streams_output_and_cancels() {
    let conn = spawn_server();
    let request = ExecRequest {
        program: "sh".into(),
        args: vec!["-c".into(), "printf out; printf err >&2; exit 3".into()],
        cwd: "/".into(),
        env: vec![("ZPAD_TEST_ENV".into(), "value".into())],
        stdin: Vec::new(),
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = conn
        .exec(&request, None, |source, data| match source {
            OutputSource::Stdout => stdout.extend_from_slice(data),
            OutputSource::Stderr => stderr.extend_from_slice(data),
        })
        .unwrap();
    assert_eq!(code, Some(3));
    assert_eq!(stdout, b"out");
    assert_eq!(stderr, b"err");

    let echo = ExecRequest {
        program: "cat".into(),
        args: vec![],
        cwd: String::new(),
        env: vec![],
        stdin: b"piped input".to_vec(),
    };
    let mut out = Vec::new();
    let code = conn.exec(&echo, None, |_, data| out.extend_from_slice(data)).unwrap();
    assert_eq!(code, Some(0));
    assert_eq!(out, b"piped input");

    let missing = ExecRequest {
        program: "/nonexistent-program".into(),
        ..Default::default()
    };
    assert!(conn.exec(&missing, None, |_, _| {}).is_err());

    // 取消长时间运行的命令。
    let sleeper = ExecRequest {
        program: "sh".into(),
        args: vec!["-c".into(), "echo begin; sleep 30".into()],
        ..Default::default()
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        cancel_thread.store(true, Ordering::Relaxed);
    });
    let started = std::time::Instant::now();
    let result = conn.exec(&sleeper, Some(&cancel), |_, _| {});
    assert!(result.unwrap_err().is_cancelled());
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    // 取消后连接仍然可用。
    conn.ping().unwrap();
}

#[test]
fn watch_reports_changes_and_stops() {
    let dir = Scratch::new("watch");
    let conn = Arc::new(spawn_server());
    let (tx, rx) = std::sync::mpsc::channel();
    conn.set_event_handler(move |event| {
        let _ = tx.send(event);
    });
    let watch_id = conn.watch(&path_str(&dir)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    std::fs::write(dir.join("new.txt"), "hi").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut seen = false;
    while std::time::Instant::now() < deadline {
        if let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
            if event.watch_id == watch_id
                && (event.rescan || event.paths.iter().any(|path| path.ends_with("new.txt")))
            {
                seen = true;
                break;
            }
        }
    }
    assert!(seen, "did not receive watch event");
    conn.unwatch(watch_id).unwrap();
    conn.ping().unwrap();
}

fn deploy_program() -> ServerProgram {
    let bytes = std::fs::read(env!("CARGO_BIN_EXE_zpad-server")).unwrap();
    ServerProgram::from_content(ServerProgram::local_system(), bytes)
}

fn local_bootstrap_command(deploy: &Deploy) -> Command {
    // 与 Deploy::ssh_command 相同的远端命令词，但直接在本机运行，不经过 ssh。
    let words = deploy.command_words().unwrap();
    let mut command = Command::new(&words[0]);
    command.args(&words[1..]);
    command
}

#[test]
fn deploy_uploads_server_once_and_reuses_it() {
    let dir = Scratch::new("deploy");
    let scratch = dir.join("upload dir");
    let program = deploy_program();
    let digest = program.digest.clone();
    let size = program.size;
    let deploy = Deploy {
        dir: path_str(&scratch),
        programs: vec![program],
    };
    let abort = Abort::new();
    let stages = std::sync::Mutex::new(Vec::new());
    let command = local_bootstrap_command(&deploy);
    let conn = Connection::deploy(command, &deploy, &abort, &|stage| {
        stages.lock().unwrap().push(stage);
    })
    .expect("deploy");
    assert_eq!(conn.host_info().version, zpad_remote::wire::PROTOCOL_VERSION);
    let stages = stages.lock().unwrap().clone();
    assert!(stages.contains(&Stage::Uploading), "{stages:?}");
    assert!(stages.contains(&Stage::Starting), "{stages:?}");
    let uploaded = scratch.join(&digest).join("zpad-server");
    assert!(uploaded.is_file());
    assert_eq!(std::fs::metadata(&uploaded).unwrap().len(), size);
    // 上传后的程序可以读写文件。
    std::fs::write(scratch.join("probe.txt"), "probe").unwrap();
    let (bytes, _) = conn
        .read_file(&path_str(&scratch.join("probe.txt")), 1024, None)
        .unwrap();
    assert_eq!(bytes, b"probe");
    conn.shutdown();

    // 第二次连接：远端已有相同大小的服务程序，不再上传（目录内容不变）。
    let deploy = Deploy {
        dir: path_str(&scratch),
        programs: vec![deploy_program()],
    };
    let stages = std::sync::Mutex::new(Vec::new());
    let command = local_bootstrap_command(&deploy);
    let conn = Connection::deploy(command, &deploy, &abort, &|stage| {
        stages.lock().unwrap().push(stage);
    })
    .expect("second deploy");
    conn.ping().unwrap();
    let stages = stages.lock().unwrap().clone();
    assert!(!stages.contains(&Stage::Uploading), "{stages:?}");
    conn.shutdown();
}

#[test]
fn deploy_reports_unsupported_and_aborted() {
    let dir = Scratch::new("deploy-errors");
    let program = ServerProgram::from_content("Plan9-mips".into(), b"not really a server".to_vec());
    let deploy = Deploy {
        dir: path_str(&dir),
        programs: vec![program],
    };
    let abort = Abort::new();
    let command = local_bootstrap_command(&deploy);
    let error = Connection::deploy(command, &deploy, &abort, &|_| {}).unwrap_err();
    match error {
        ConnectError::Unsupported(system) => assert_eq!(system, ServerProgram::local_system()),
        other => panic!("unexpected error: {other:?}"),
    }

    // 立即中止。
    let deploy = Deploy {
        dir: path_str(&dir),
        programs: vec![deploy_program()],
    };
    let abort = Abort::new();
    abort.abort();
    let command = local_bootstrap_command(&deploy);
    let error = Connection::deploy(command, &deploy, &abort, &|_| {}).unwrap_err();
    assert!(matches!(error, ConnectError::Aborted));
}

fn ssh_env() -> Option<(String, String, String)> {
    let target = std::env::var("ZPAD_TEST_SSH_TARGET").ok()?;
    let key = std::env::var("ZPAD_TEST_SSH_KEY").ok()?;
    let dir = std::env::var("ZPAD_TEST_SSH_DIR").ok()?;
    Some((target, key, dir))
}

#[test]
fn over_ssh_deploy_read_save_and_search() {
    let Some((target_str, key, remote_dir)) = ssh_env() else {
        eprintln!("skipping real ssh test: set ZPAD_TEST_SSH_TARGET/KEY/DIR");
        return;
    };
    let target = Target::new(&target_str).expect("target");
    let dir = Scratch::new("ssh-local");
    let programs = vec![deploy_program()];
    let server_dir = format!("{remote_dir}/zpad-test-server-{}", std::process::id());
    let deploy = Deploy {
        dir: server_dir.clone(),
        programs,
    };
    let options = SshOptions {
        batch: true,
        keep_alive: true,
        connect_timeout: true,
        identity: Some(PathBuf::from(key)),
        extra_args: vec![
            "-o".into(),
            "StrictHostKeyChecking=accept-new".into(),
            "-o".into(),
            format!("UserKnownHostsFile={}/known_hosts", dir.display()),
        ],
    };
    let command = deploy.ssh_command(&target, options).unwrap();
    let abort = Abort::new();
    let conn = Connection::deploy(command, &deploy, &abort, &|_| {}).expect("ssh deploy");
    let info = conn.host_info();
    assert!(info.home.starts_with('/'));
    assert!(!info.server_path.is_empty());

    let remote_root = format!("{remote_dir}/zpad-remote-{}-test", std::process::id());
    let _ = conn.remove_all(&remote_root);
    conn.create_dir(&remote_root, true).unwrap();
    let file = format!("{remote_root}/hello.rs");
    conn.write_file(&file, b"fn main() {\n    println!(\"needle\");\n}\n", None, true)
        .unwrap();
    let (bytes, meta) = conn.read_file(&file, 1 << 20, None).unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("needle"));
    assert!(meta.is_file());
    let request = SearchRequest {
        root: remote_root.clone(),
        query: "needle".into(),
        case_sensitive: true,
        whole_word: false,
        regex: false,
        show_hidden: false,
        include: vec![],
        exclude: vec![],
        max_total: 100,
        max_per_file: 10,
        max_file_bytes: 1 << 20,
    };
    let mut hits = Vec::new();
    conn.search(&request, None, |hit| hits.push(hit)).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, file);
    conn.remove_all(&remote_root).unwrap();
    conn.remove_all(&server_dir).unwrap();
    conn.shutdown();
}

#[test]
fn askpass_handles_host_key_confirmation() {
    let Some((target_str, key, remote_dir)) = ssh_env() else {
        eprintln!("skipping askpass ssh test: set ZPAD_TEST_SSH_TARGET/KEY/DIR");
        return;
    };
    let target = Target::new(&target_str).expect("target");
    let dir = Scratch::new("askpass");
    let socket = PathBuf::from(format!("/media/test/data1/zpad-winc/tmp/zpa-{}.sock", std::process::id()));
    let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&prompts);
    let host = AskpassHost::bind(
        &socket,
        Arc::new(move |prompt: AskpassPrompt| {
            seen.lock().unwrap().push((prompt.kind, prompt.prompt.clone()));
            assert_eq!(prompt.kind, AskpassKind::Confirm, "{}", prompt.prompt);
            let _ = prompt.reply.send(zpad_remote::askpass::AskpassAnswer::yes());
        }),
    )
    .unwrap();
    let server_dir = format!("{remote_dir}/zpad-askpass-server-{}", std::process::id());
    let deploy = Deploy {
        dir: server_dir.clone(),
        programs: vec![deploy_program()],
    };
    let options = SshOptions {
        batch: false,
        keep_alive: true,
        connect_timeout: true,
        identity: Some(PathBuf::from(key)),
        extra_args: vec![
            "-o".into(),
            format!("UserKnownHostsFile={}/known_hosts", dir.display()),
            "-o".into(),
            "StrictHostKeyChecking=ask".into(),
        ],
    };
    let mut command = deploy.ssh_command(&target, options).unwrap();
    configure_command(
        &mut command,
        Path::new(env!("CARGO_BIN_EXE_zpad-server")),
        &socket,
    );
    let abort = Abort::new();
    let conn = Connection::deploy(command, &deploy, &abort, &|_| {})
        .expect("deploy with askpass host-key confirmation");
    conn.ping().unwrap();
    let prompts = prompts.lock().unwrap().clone();
    assert!(!prompts.is_empty());
    assert!(prompts.iter().any(|(_, text)| text.to_lowercase().contains("authenticity")));
    assert!(dir.join("known_hosts").is_file());
    conn.remove_all(&server_dir).unwrap();
    conn.shutdown();
    drop(host);
    assert!(!socket.exists());
}

#[test]
fn large_transfers_large_directories_and_large_requests_round_trip() {
    let dir = Scratch::new("large");
    let conn = spawn_server();
    let root = path_str(&dir);

    // 20 MB chunked save and read back.
    let content: Vec<u8> = (0..(20u32 * 1024 * 1024))
        .map(|i| ((i.wrapping_mul(31)).wrapping_add(i / 251) & 0xff) as u8)
        .collect();
    let big_path = format!("{root}/big20.bin");
    conn.write_file(&big_path, &content, None, false).unwrap();
    let (read_back, meta) = conn.read_file(&big_path, 24 << 20, None).unwrap();
    assert_eq!(meta.size, content.len() as u64);
    assert_eq!(read_back.len(), content.len());
    assert!(read_back == content, "20 MB content mismatch");

    // A request payload larger than one frame is split into PART frames.
    let big_two_and_a_half: Vec<u8> = (0..2_600_000u32).map(|i| (i % 253) as u8).collect();
    let created = conn
        .create_new(&format!("{root}/created-big.bin"), &big_two_and_a_half)
        .unwrap();
    assert_eq!(created.size, big_two_and_a_half.len() as u64);
    assert!(std::fs::read(dir.join("created-big.bin")).unwrap() == big_two_and_a_half);

    // Directory listings stream in batches for large folders.
    let many = dir.join("many");
    std::fs::create_dir(&many).unwrap();
    for index in 0..1500u32 {
        std::fs::write(many.join(format!("f{index:05}.txt")), "x").unwrap();
    }
    let entries = conn.read_dir(&path_str(&many)).unwrap();
    assert_eq!(entries.len(), 1500);

    // Large stdin (PART frames) and large streamed stdout.
    let stdin: Vec<u8> = (0..1_500_000u32).map(|i| (i % 251) as u8).collect();
    let echo = ExecRequest {
        program: "cat".into(),
        args: vec![],
        cwd: String::new(),
        env: vec![],
        stdin: stdin.clone(),
    };
    let mut out = Vec::new();
    let code = conn
        .exec(&echo, None, |_, data| out.extend_from_slice(data))
        .unwrap();
    assert_eq!(code, Some(0));
    assert_eq!(out.len(), stdin.len());
    assert!(out == stdin, "exec stdin/stdout mismatch");

    // Other requests stay responsive while a large read is in flight.
    let conn = Arc::new(conn);
    let reader_conn = Arc::clone(&conn);
    let path = big_path.clone();
    let handle = std::thread::spawn(move || {
        let mut total = 0usize;
        let mut offset = 0u64;
        loop {
            let (data, eof) = reader_conn.read_range(&path, offset, 1 << 20).unwrap();
            total += data.len();
            offset += data.len() as u64;
            if eof || data.is_empty() {
                break;
            }
        }
        total
    });
    for _ in 0..20 {
        conn.ping().unwrap();
        assert!(conn.stat(&root, true).unwrap().is_dir());
    }
    assert_eq!(handle.join().unwrap(), 20 * 1024 * 1024);

    // Cancellation aborts a large read promptly.
    let cancel = AtomicBool::new(true);
    assert!(conn.read_file(&big_path, 24 << 20, Some(&cancel)).unwrap_err().is_cancelled());
}
