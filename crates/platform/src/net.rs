//! Local network interface enumeration for building copyable OpenAI gateway Base URLs.

use std::net::Ipv4Addr;

/// Returns local IPv4 addresses sorted for gateway endpoint display:
/// `127.0.0.1` first, followed by all `192.168.0.0/16` addresses, then other non-link-local IPv4s.
#[must_use]
pub fn local_ipv4_addresses() -> Vec<Ipv4Addr> {
    #[cfg(windows)]
    let raw = enumerate_ipv4_win();
    #[cfg(not(windows))]
    let raw = vec![Ipv4Addr::LOCALHOST];

    sort_and_dedup_ipv4(raw)
}

/// Returns the preferred display host for `configured_host`:
/// when bound to `0.0.0.0` (LAN mode), prefers the first `192.168.0.0/16` (or non-loopback)
/// local IPv4 address; otherwise returns `configured_host` (falling back to `127.0.0.1`).
#[must_use]
pub fn preferred_display_host(configured_host: &str, local_ips: &[Ipv4Addr]) -> String {
    let trimmed = configured_host.trim();
    if trimmed == "0.0.0.0" {
        if let Some(lan) = local_ips.iter().find(|ip| **ip != Ipv4Addr::LOCALHOST) {
            return lan.to_string();
        }
        return "127.0.0.1".to_owned();
    }
    if trimmed.is_empty() {
        "127.0.0.1".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Builds deduplicated `http://<host>:<port>/v1` candidate URLs from `configured_host`, `port`,
/// and detected `local_ips`.
///
/// When `configured_host` is `0.0.0.0` (LAN mode), the primary LAN IPv4 (`192.168.x.x` first)
/// is placed first so it becomes the default URL; in localhost mode `127.0.0.1` is placed first.
#[must_use]
pub fn build_endpoint_urls(
    configured_host: &str,
    port: u16,
    local_ips: &[Ipv4Addr],
) -> Vec<String> {
    let mut urls = Vec::new();
    let mut push_unique = |url: String| {
        if !urls.iter().any(|u| u == &url) {
            urls.push(url);
        }
    };

    let host_trimmed = configured_host.trim();
    if host_trimmed == "0.0.0.0" {
        for ip in local_ips.iter().filter(|ip| **ip != Ipv4Addr::LOCALHOST) {
            push_unique(format!("http://{ip}:{port}/v1"));
        }
        push_unique(format!("http://127.0.0.1:{port}/v1"));
    } else {
        push_unique(format!("http://127.0.0.1:{port}/v1"));
        if !host_trimmed.is_empty() && host_trimmed != "127.0.0.1" && host_trimmed != "localhost" {
            push_unique(format!("http://{host_trimmed}:{port}/v1"));
        }
        for ip in local_ips {
            push_unique(format!("http://{ip}:{port}/v1"));
        }
    }

    urls
}

fn sort_and_dedup_ipv4(mut addrs: Vec<Ipv4Addr>) -> Vec<Ipv4Addr> {
    addrs.retain(|ip| !ip.is_unspecified() && !ip.is_link_local() && !ip.is_broadcast());
    if !addrs.contains(&Ipv4Addr::LOCALHOST) {
        addrs.push(Ipv4Addr::LOCALHOST);
    }
    addrs.sort_by_key(|ip| {
        let octets = ip.octets();
        let rank: u8 = if *ip == Ipv4Addr::LOCALHOST {
            0
        } else if octets[0] == 192 && octets[1] == 168 {
            1
        } else if octets[0] == 10 || (octets[0] == 172 && (16..=31).contains(&octets[1])) {
            2
        } else {
            3
        };
        (rank, octets)
    });
    addrs.dedup();
    addrs
}

#[cfg(windows)]
fn enumerate_ipv4_win() -> Vec<Ipv4Addr> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetIpAddrTable, MIB_IPADDRROW_XP, MIB_IPADDRTABLE,
    };

    let mut buf_size: u32 = 0;
    // SAFETY: Querying required buffer size by passing a null table pointer.
    let first = unsafe { GetIpAddrTable(std::ptr::null_mut(), &raw mut buf_size, 0) };
    if first != ERROR_INSUFFICIENT_BUFFER && first != NO_ERROR {
        return vec![Ipv4Addr::LOCALHOST];
    }
    if buf_size == 0 {
        return vec![Ipv4Addr::LOCALHOST];
    }

    // Allocate as `Vec<u64>` so alignment is >= align_of::<MIB_IPADDRTABLE>().
    let words = (buf_size as usize).div_ceil(std::mem::size_of::<u64>());
    let mut storage = vec![0u64; words];
    let table_ptr = storage.as_mut_ptr().cast::<MIB_IPADDRTABLE>();
    // SAFETY: `storage` is at least `buf_size` bytes long and properly aligned for `MIB_IPADDRTABLE`.
    let status = unsafe { GetIpAddrTable(table_ptr, &raw mut buf_size, 0) };
    if status != NO_ERROR {
        return vec![Ipv4Addr::LOCALHOST];
    }

    // SAFETY: `GetIpAddrTable` succeeded and initialized `dwNumEntries` and the trailing array.
    let count = unsafe { (*table_ptr).dwNumEntries } as usize;
    let header_offset = std::mem::offset_of!(MIB_IPADDRTABLE, table);
    let max_fit =
        (buf_size as usize).saturating_sub(header_offset) / std::mem::size_of::<MIB_IPADDRROW_XP>();
    let n = count.min(max_fit);

    let mut out = Vec::with_capacity(n);
    // SAFETY: `table_ptr` points to a valid `MIB_IPADDRTABLE` filled by `GetIpAddrTable`.
    let rows_ptr = unsafe { std::ptr::addr_of!((*table_ptr).table).cast::<MIB_IPADDRROW_XP>() };
    for i in 0..n {
        // SAFETY: `i < n <= max_fit`, so `rows_ptr.add(i)` stays within the allocated buffer.
        let entry_ptr = unsafe { rows_ptr.add(i) };
        // SAFETY: `entry_ptr` points to an initialized `MIB_IPADDRROW_XP` element.
        let row = unsafe { *entry_ptr };
        // `dwAddr` is stored in network byte order; `to_ne_bytes()` yields `[a, b, c, d]`.
        let ip = Ipv4Addr::from(row.dwAddr.to_ne_bytes());
        out.push(ip);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_localhost_then_192_168_then_other_private_ips() {
        let sorted = sort_and_dedup_ipv4(vec![
            Ipv4Addr::new(10, 0, 0, 5),
            Ipv4Addr::new(169, 254, 1, 2),
            Ipv4Addr::new(192, 168, 1, 21),
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(192, 168, 1, 21),
        ]);
        assert_eq!(
            sorted,
            vec![
                Ipv4Addr::LOCALHOST,
                Ipv4Addr::new(192, 168, 1, 10),
                Ipv4Addr::new(192, 168, 1, 21),
                Ipv4Addr::new(10, 0, 0, 5),
            ]
        );
    }

    #[test]
    fn builds_endpoint_urls_with_127_and_lan_ips() {
        let ips = vec![
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(192, 168, 1, 21),
            Ipv4Addr::new(192, 168, 56, 1),
        ];
        // LAN mode (0.0.0.0) puts 192.168.x.x first.
        let lan_urls = build_endpoint_urls("0.0.0.0", 15554, &ips);
        assert_eq!(
            lan_urls,
            vec![
                "http://192.168.1.21:15554/v1",
                "http://192.168.56.1:15554/v1",
                "http://127.0.0.1:15554/v1",
            ]
        );
        // Localhost mode puts 127.0.0.1 first.
        let local_urls = build_endpoint_urls("127.0.0.1", 15554, &ips);
        assert_eq!(
            local_urls,
            vec![
                "http://127.0.0.1:15554/v1",
                "http://192.168.1.21:15554/v1",
                "http://192.168.56.1:15554/v1",
            ]
        );
        assert_eq!(preferred_display_host("0.0.0.0", &ips), "192.168.1.21");
        assert_eq!(preferred_display_host("127.0.0.1", &ips), "127.0.0.1");
    }

    #[test]
    fn local_ipv4_always_includes_loopback() {
        let ips = local_ipv4_addresses();
        assert_eq!(ips.first(), Some(&Ipv4Addr::LOCALHOST));
    }
}
