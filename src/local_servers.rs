//! Discover listeners started by the workspace's live terminals.

use serde::Serialize;

use crate::server::App;

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalServer {
    pub host: String,
    pub port: u16,
    pub url: String,
    pub process_name: Option<String>,
    pub pid: u32,
    pub terminal: TerminalOwner,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TerminalOwner {
    pub thread_id: String,
    pub terminal_id: &'static str,
}

pub(crate) async fn scan(app: &App, thread: Option<i64>) -> Vec<LocalServer> {
    #[cfg(target_os = "linux")]
    {
        let terminals: std::collections::HashMap<u32, i64> = app
            .terminals
            .summaries()
            .await
            .into_iter()
            .filter(|(id, _, running, _)| *running && thread.is_none_or(|thread| thread == *id))
            .filter_map(|(id, _, _, pid)| Some((pid?, id)))
            .collect();
        if terminals.is_empty() {
            return Vec::new();
        }
        return tokio::task::spawn_blocking(move || linux::scan(&terminals))
            .await
            .unwrap_or_default();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (app, thread);
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        collections::{BTreeMap, HashMap},
        fs::{File, read_dir, read_link},
        io::{BufRead, BufReader},
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        path::Path,
    };

    use super::{LocalServer, TerminalOwner};
    use crate::diagnostics::{LocalProcess, local_processes};

    pub(super) fn scan(terminals: &HashMap<u32, i64>) -> Vec<LocalServer> {
        let processes = local_processes();
        let sockets = listener_sockets();
        let mut servers = BTreeMap::new();
        for (&pid, process) in &processes {
            let Some(thread_id) = terminal_owner(pid, &processes, terminals) else {
                continue;
            };
            if !process.still_live(pid) {
                continue;
            }
            let listeners: Vec<_> = read_dir(format!("/proc/{pid}/fd"))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| {
                    let inode = socket_inode(&read_link(entry.path()).ok()?)?;
                    sockets.get(&inode).copied()
                })
                .collect();
            if listeners.is_empty() || !process.still_live(pid) {
                continue;
            }
            for (host, port) in listeners {
                let url_host = match host {
                    IpAddr::V4(address) => address.to_string(),
                    IpAddr::V6(address) => format!("[{address}]"),
                };
                servers
                    .entry((thread_id, host, port))
                    .or_insert_with(|| LocalServer {
                        host: host.to_string(),
                        port,
                        url: format!("http://{url_host}:{port}/"),
                        process_name: Some(process.name.clone()),
                        pid,
                        terminal: TerminalOwner {
                            thread_id: thread_id.to_string(),
                            terminal_id: "default",
                        },
                    });
            }
        }
        servers.into_values().collect()
    }

    fn terminal_owner(
        pid: u32,
        processes: &BTreeMap<u32, LocalProcess>,
        terminals: &HashMap<u32, i64>,
    ) -> Option<i64> {
        // Start above the process. An interactive terminal shell itself
        // is infrastructure, not a project server.
        let mut parent = processes.get(&pid)?.parent;
        for _ in 0..processes.len() {
            if let Some(thread_id) = terminals.get(&parent) {
                return Some(*thread_id);
            }
            parent = processes.get(&parent)?.parent;
        }
        None
    }

    fn listener_sockets() -> HashMap<u64, (IpAddr, u16)> {
        [("/proc/net/tcp", false), ("/proc/net/tcp6", true)]
            .into_iter()
            .filter_map(|(path, ipv6)| Some((File::open(path).ok()?, ipv6)))
            .flat_map(|(file, ipv6)| {
                BufReader::new(file)
                    .lines()
                    .map_while(Result::ok)
                    .filter_map(move |line| parse_listener(&line, ipv6))
            })
            .collect()
    }

    fn parse_listener(line: &str, ipv6: bool) -> Option<(u64, (IpAddr, u16))> {
        let mut fields = line.split_whitespace();
        let (address, port) = fields.nth(1)?.split_once(':')?;
        if fields.nth(1)? != "0A" {
            return None;
        }
        let inode = fields.nth(5)?.parse().ok()?;
        let port = u16::from_str_radix(port, 16)
            .ok()
            .filter(|port| *port > 0)?;
        let address = if ipv6 {
            if address.len() != 32 || !address.is_ascii() {
                return None;
            }
            // Linux prints IPv6 addresses as four host-order u32 words.
            let mut bytes = [0_u8; 16];
            for (index, word) in bytes.chunks_exact_mut(4).enumerate() {
                let start = index * 8;
                let number = u32::from_str_radix(&address[start..start + 8], 16).ok()?;
                word.copy_from_slice(&number.to_ne_bytes());
            }
            let address = Ipv6Addr::from(bytes);
            IpAddr::V6(if address.is_unspecified() {
                Ipv6Addr::LOCALHOST
            } else {
                address
            })
        } else {
            let number = u32::from_str_radix(address, 16).ok()?;
            let address = Ipv4Addr::from(number.to_ne_bytes());
            IpAddr::V4(if address.is_unspecified() {
                Ipv4Addr::LOCALHOST
            } else {
                address
            })
        };
        address.is_loopback().then_some((inode, (address, port)))
    }

    fn socket_inode(path: &Path) -> Option<u64> {
        path.to_str()?
            .strip_prefix("socket:[")?
            .strip_suffix(']')?
            .parse()
            .ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn lists_only_loopback_or_wildcard_listeners() {
            let row = |local: &str, state: &str| {
                format!("0: {local} 00000000:0000 {state} 0:0 00:0 0 1000 0 42 1")
            };
            let ipv4 = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
            assert_eq!(
                parse_listener(&row(&format!("{ipv4}:0BB8"), "0A"), false),
                Some((42, (IpAddr::V4(Ipv4Addr::LOCALHOST), 3000))),
            );
            assert_eq!(parse_listener(&row("00000000:0BB8", "01"), false), None);
            let outside = format!("{:08X}", u32::from_ne_bytes([10, 0, 0, 4]));
            assert_eq!(
                parse_listener(&row(&format!("{outside}:0BB8"), "0A"), false),
                None
            );
            assert_eq!(
                parse_listener(&row("00000000000000000000000000000000:1F90", "0A"), true),
                Some((42, (IpAddr::V6(Ipv6Addr::LOCALHOST), 8080))),
            );
        }
    }
}
