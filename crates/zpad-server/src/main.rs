//! 运行在远端主机上的服务进程。
//!
//! 由本机的 zpad 经 `ssh` 启动，从标准输入读取请求、把应答写到标准输出（见
//! `zpad_remote::server::serve`）；不监听端口，标准输入结束时退出。
//! 设置 `ZPAD_ASKPASS_SOCKET` 时作为 ssh 的 askpass 辅助进程运行（测试与部署脚本共用）。

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = zpad_remote::askpass::helper_from_args(&args) {
        return ExitCode::from(code.clamp(0, 255) as u8);
    }
    match zpad_remote::server::run_stdio() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
