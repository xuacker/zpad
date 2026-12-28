//! 连接目标：传给 `ssh` 的主机写法，可带端口（`[user@]host[:port]`）。

const MAX_LEN: usize = 200;

/// 连接目标：可以是 `~/.ssh/config` 中的别名、主机名或 `用户@主机`，其后可以有 `:端口`。
/// IPv6 地址写在方括号中，如 `[fe80::1]:2222`。主机部分只接受字母、数字和 `.`、`_`、`-`、
/// `@`、`:`、`[`、`]`、`%`，且不以 `-` 开头。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Target(String);

impl Target {
    pub fn new(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_LEN || !is_ssh_target(text) {
            return None;
        }
        Some(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 主机部分，可直接作为 `ssh` 的主机参数；方括号去掉。
    pub fn host(&self) -> String {
        let host = split(&self.0).0;
        host.replace(['[', ']'], "")
    }

    /// 指定端口；没有指定时返回 `None`。
    pub fn port(&self) -> Option<u16> {
        split(&self.0).1.and_then(|port| port.parse().ok())
    }

    /// 由主机和端口构造：`host` 可以带 `user@`，IPv6 可以不带方括号。
    pub fn with_port(host: &str, port: Option<u16>) -> Option<Self> {
        let host = host.trim();
        if host.is_empty() {
            return None;
        }
        let (user, address) = host
            .rsplit_once('@')
            .map_or(("", host), |(user, address)| (&host[..=user.len()], address));
        let address = address.strip_prefix('[').and_then(|a| a.strip_suffix(']')).unwrap_or(address);
        let address = if is_ipv6(address) {
            format!("[{address}]")
        } else {
            address.to_owned()
        };
        match port {
            Some(port) => Self::new(&format!("{user}{address}:{port}")),
            None => Self::new(&format!("{user}{address}")),
        }
    }

    /// 用于界面标签的名称：`host:port` 去掉可能存在的方括号。
    pub fn display(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 按 `主机` 与可选的 `:端口` 拆分；IPv6 方括号内的冒号不算。
fn split(text: &str) -> (&str, Option<&str>) {
    // 方括号地址可以出现在可选的 `user@` 之后。
    let (prefix_len, address) = match text.rfind('@') {
        Some(index) => (index + 1, &text[index + 1..]),
        None => (0, text),
    };
    if let Some(rest) = address.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let host_end = prefix_len + 1 + close + 1;
            let host = &text[..host_end];
            let tail = &text[host_end..];
            return match tail.strip_prefix(':') {
                Some(port) => (host, Some(port)),
                None => (host, None),
            };
        }
    }
    // 最后一个冒号之后全是数字时才当作端口；普通 IPv6 地址不允许不带方括号写端口。
    if let Some((host, port)) = text.rsplit_once(':') {
        if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && !host.contains(':') {
            return (host, Some(port));
        }
    }
    (text, None)
}

fn is_ipv6(address: &str) -> bool {
    address.contains(':')
}

fn is_ssh_target(text: &str) -> bool {
    if text.starts_with('-') || text.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let (host, port) = split(text);
    if let Some(port) = port {
        if port.is_empty()
            || port.len() > 5
            || port.starts_with('0')
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().ok().is_none_or(|p| p == 0)
        {
            return false;
        }
    }
    if host.is_empty() {
        return false;
    }
    let (user, address) = match host.rsplit_once('@') {
        Some((user, address)) => (Some(user), address),
        None => (None, host),
    };
    if let Some(user) = user {
        if user.is_empty()
            || !user
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return false;
        }
    }
    if let Some(rest) = address.strip_prefix('[').and_then(|a| a.strip_suffix(']')) {
        return !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '%' | '_' | '-'));
    }
    !address.is_empty()
        && address
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hosts_ports_and_users() {
        let a = Target::new("alice@example.com").unwrap();
        assert_eq!(a.host(), "alice@example.com");
        assert_eq!(a.port(), None);
        let b = Target::new("alice@192.168.1.2:2222").unwrap();
        assert_eq!(b.host(), "alice@192.168.1.2");
        assert_eq!(b.port(), Some(2222));
        let c = Target::new("user@[fe80::1%eth0]:2200").unwrap();
        assert_eq!(c.host(), "user@fe80::1%eth0");
        assert_eq!(c.port(), Some(2200));
        assert_eq!(
            Target::with_port("user@127.0.0.1", Some(22422)).unwrap().as_str(),
            "user@127.0.0.1:22422"
        );
        assert_eq!(
            Target::with_port("[::1]", Some(22)).unwrap().as_str(),
            "[::1]:22"
        );
        assert!(Target::new("-oProxyCommand=x").is_none());
        assert!(Target::new("host name").is_none());
        assert!(Target::new("host:0").is_none());
        assert!(Target::new("host:022").is_none());
    }
}
