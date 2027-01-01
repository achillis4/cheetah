use anyhow::Result;
use rpc::proto;

/// The ports that programs of the user listen on.
#[cfg(target_os = "linux")]
pub fn listening_ports() -> Result<Vec<proto::ListeningPort>> {
    use std::collections::{BTreeMap, HashMap};

    let mut ports_by_inode = HashMap::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        // A host without IPv6 has no table for it.
        let Ok(table) = std::fs::read_to_string(table) else {
            continue;
        };
        ports_by_inode.extend(parse_table(&table));
    }

    let mut processes = BTreeMap::new();
    for entry in std::fs::read_dir("/proc")? {
        let directory = entry?.path();
        // Processes can end at any time, and those of other users can't be read.
        let Ok(files) = std::fs::read_dir(directory.join("fd")) else {
            continue;
        };
        for file in files.flatten() {
            let Some(port) = std::fs::read_link(file.path()).ok().and_then(|target| {
                let inode = target
                    .to_str()?
                    .strip_prefix("socket:[")?
                    .strip_suffix(']')?
                    .parse::<u64>()
                    .ok()?;
                ports_by_inode.get(&inode).copied()
            }) else {
                continue;
            };
            if let Ok(name) = std::fs::read_to_string(directory.join("comm")) {
                processes
                    .entry(port)
                    .or_insert_with(|| name.trim().to_string());
            }
        }
    }
    Ok(processes
        .into_iter()
        .map(|(port, process)| proto::ListeningPort {
            port: u32::from(port),
            process,
        })
        .collect())
}

#[cfg(not(target_os = "linux"))]
pub fn listening_ports() -> Result<Vec<proto::ListeningPort>> {
    Ok(Vec::new())
}

/// The inodes and ports of the sockets that listen, from a table in `/proc/net`.
#[cfg(any(target_os = "linux", test))]
fn parse_table(table: &str) -> impl Iterator<Item = (u64, u16)> {
    const LISTENING: &str = "0A";

    table.lines().skip(1).filter_map(|line| {
        let mut columns = line.split_whitespace();
        let (_, port) = columns.nth(1)?.rsplit_once(':')?;
        if columns.nth(1)? != LISTENING {
            return None;
        }
        let inode = columns.nth(5)?;
        Some((inode.parse().ok()?, u16::from_str_radix(port, 16).ok()?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parsing_the_table() {
        let table = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4242 1 0 100 0 0 10 0
   1: 0100007F:0BB8 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000        0 4243 1 0 20 4 30 10 -1
   2: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 99 1 0 100 0 0 10 0
";
        assert_eq!(
            parse_table(table).collect::<Vec<_>>(),
            [(4242, 3000), (99, 8080)]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_finding_our_own_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = u32::from(listener.local_addr().unwrap().port());
        let is_listed = || {
            listening_ports()
                .unwrap()
                .iter()
                .any(|listening| listening.port == port && !listening.process.is_empty())
        };
        assert!(is_listed());
        drop(listener);
        assert!(!is_listed());
    }
}
