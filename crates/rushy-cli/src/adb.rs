//! `adb-find` scans the local network for Android devices with ADB over
//! Wi-Fi; `adb-connect` connects (or pairs) to one of the devices it found.

use std::collections::BTreeSet;
use std::io::{self, BufRead as _, Write as _};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, bail};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::app::App;

/// Port of `adb tcpip 5555`.
const PORT: u16 = 5555;
/// Parallel TCP scan workers; `adb mdns services` runs next to them.
const WORKERS: u8 = 4;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
const MDNS_TIMEOUT: Duration = Duration::from_secs(5);
const IFCONFIG_TIMEOUT: Duration = Duration::from_secs(2);
const CACHE_MAX_AGE: Duration = Duration::from_mins(5);
const CACHE: &str = "adb-devices.txt";
const DEFAULT_NETMASK: u32 = 0xFFFF_FF00;

fn cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CACHE)
}

fn is_cgnat(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

fn is_vpn_iface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "utun",
        "tun",
        "tap",
        "ppp",
        "ipsec",
        "wg",
        "tailscale",
        "zt",
        "awdl",
        "llw",
        "anpi",
        "bridge",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IfaceAddr {
    name: String,
    ip: Ipv4Addr,
    netmask: u32,
}

fn parse_ifconfig_ipv4(text: &str) -> Vec<IfaceAddr> {
    let mut out = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_usable = false;

    for line in text.lines() {
        if !line.starts_with([' ', '\t']) {
            cur_name = None;
            cur_usable = false;
            if let Some((name, rest)) = line.split_once(':') {
                let flags = rest
                    .split_once('<')
                    .and_then(|(_, after)| after.split_once('>'))
                    .map_or("", |(f, _)| f);
                let has = |flag: &str| flags.split(',').any(|f| f == flag);
                if has("UP") && has("RUNNING") && !has("LOOPBACK") && !has("POINTOPOINT") {
                    cur_name = Some(name.trim().to_owned());
                    cur_usable = true;
                }
            }
            continue;
        }
        if !cur_usable {
            continue;
        }
        let Some(name) = &cur_name else { continue };
        let trimmed = line.trim_start();
        let Some(after_inet) = trimmed.strip_prefix("inet ") else {
            continue;
        };
        let mut tokens = after_inet.split_whitespace();
        let Some(ip) = tokens.next().and_then(|s| s.parse::<Ipv4Addr>().ok()) else {
            continue;
        };
        if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() {
            continue;
        }
        let mut netmask = DEFAULT_NETMASK;
        while let Some(tok) = tokens.next() {
            if tok == "netmask"
                && let Some(hex_str) = tokens.next()
                && let Some(stripped) = hex_str
                    .strip_prefix("0x")
                    .or_else(|| hex_str.strip_prefix("0X"))
                && let Ok(mask) = u32::from_str_radix(stripped, 16)
            {
                netmask = mask;
                break;
            }
        }
        out.push(IfaceAddr {
            name: name.clone(),
            ip,
            netmask,
        });
    }
    out
}

fn iface_priority(iface: &IfaceAddr) -> (u8, u8, &str) {
    let vpn = u8::from(is_vpn_iface(&iface.name) || is_cgnat(iface.ip));
    let tier = if iface.name == "en0" && iface.ip.is_private() {
        0
    } else if iface.name == "en1" && iface.ip.is_private() {
        1
    } else if iface.name.starts_with("en") && iface.ip.is_private() {
        2
    } else if iface.ip.is_private() {
        3
    } else if iface.name.starts_with("en") {
        4
    } else {
        5
    };
    (vpn, tier, iface.name.as_str())
}

fn select_lan_interface(ifaces: &[IfaceAddr]) -> Option<(Ipv4Addr, u32)> {
    ifaces
        .iter()
        .filter(|i| !is_vpn_iface(&i.name) && !is_cgnat(i.ip))
        .min_by_key(|i| iface_priority(i))
        .map(|i| (i.ip, i.netmask))
}

fn udp_route_ip() -> Result<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").context("cannot open a UDP socket")?;
    sock.connect("192.0.2.1:9")
        .context("no network route found")?;
    match sock.local_addr()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Ok(ip),
        _ => bail!("no IPv4 network address found"),
    }
}

/// Prefers a non-VPN LAN IPv4 address + netmask from `/sbin/ifconfig`, falling
/// back to a UDP default-route probe only if no LAN interface is available.
async fn local_network() -> Result<(Ipv4Addr, u32)> {
    if let Ok(Ok(out)) = timeout(
        IFCONFIG_TIMEOUT,
        Command::new("/sbin/ifconfig").kill_on_drop(true).output(),
    )
    .await
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let ifaces = parse_ifconfig_ipv4(&text);
        if let Some(lan) = select_lan_interface(&ifaces) {
            return Ok(lan);
        }
    }
    let ip = tokio::task::spawn_blocking(udp_route_ip)
        .await
        .context("network probe task panicked")??;
    Ok((ip, DEFAULT_NETMASK))
}

/// Computes the effective scan mask (narrow subnets like `/25`..`/30` keep
/// their exact mask; wider masks like `/16` are capped to `/24` around `ip`).
fn effective_scan_mask(netmask: u32) -> u32 {
    let ones = netmask.leading_ones();
    let valid = ones > 0 && ones <= 30 && netmask.trailing_zeros() == 32 - ones;
    if valid && ones >= 24 {
        netmask
    } else {
        DEFAULT_NETMASK
    }
}

/// Hosts of the scanned subnet containing `ip`, excluding network, broadcast,
/// and `ip` itself.
fn hosts(ip: Ipv4Addr, netmask: u32) -> (Ipv4Addr, u32, Vec<Ipv4Addr>) {
    let mask = effective_scan_mask(netmask);
    let prefix = mask.leading_ones();
    let own = u32::from(ip);
    let network = own & mask;
    let broadcast = network | !mask;
    let list = (network.saturating_add(1)..broadcast)
        .filter(|&addr| addr != own)
        .map(Ipv4Addr::from)
        .collect();
    (Ipv4Addr::from(network), prefix, list)
}

fn is_exec(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Resolves the `adb` binary using `path_env` (from shell state) or process
/// `PATH`, returning an actionable error if it is missing.
pub fn resolve_adb(path_env: Option<&str>) -> Result<PathBuf> {
    let dirs: Vec<PathBuf> = match path_env {
        Some(p) => std::env::split_paths(p).collect(),
        None => std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default(),
    };
    for dir in dirs {
        let candidate = dir.join("adb");
        if is_exec(&candidate) {
            return Ok(candidate);
        }
    }
    bail!(
        "`adb` was not found on PATH; install Android platform-tools \
         (e.g. `brew install --cask android-platform-tools`) or export PATH in your shell config"
    )
}

fn adb_command(adb_bin: &Path, path_env: Option<&str>) -> Command {
    let mut cmd = Command::new(adb_bin);
    if let Some(p) = path_env {
        cmd.env("PATH", p);
    }
    cmd
}

/// Normalizes an `adb` endpoint (`ip:port` or `[ipv6%zone]:port`), stripping
/// IPv6 interface scope IDs (such as `%en0`) cleanly.
#[must_use]
pub fn parse_adb_endpoint(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(addr) = s.parse::<SocketAddr>() {
        return (addr.port() != 0).then(|| addr.to_string());
    }
    // Bracketed IPv6 with zone ID: `[fe80::1%en0]:39421`
    if let Some(rest) = s.strip_prefix('[')
        && let Some((host_zone, port_str)) = rest.split_once("]:")
        && let Some((host, zone)) = host_zone.split_once('%')
        && !zone.is_empty()
        && let (Ok(ip), Ok(port)) = (host.parse::<Ipv6Addr>(), port_str.parse::<u16>())
        && port != 0
    {
        return Some(format!("[{ip}]:{port}"));
    }
    // Unbracketed IPv6 with zone ID: `fe80::1%en0:39421`
    if let Some((host_zone, port_str)) = s.rsplit_once(':')
        && let Some((host, zone)) = host_zone.split_once('%')
        && !zone.is_empty()
        && let (Ok(ip), Ok(port)) = (host.parse::<Ipv6Addr>(), port_str.parse::<u16>())
        && port != 0
    {
        return Some(format!("[{ip}]:{port}"));
    }
    None
}

fn parse_mdns_services(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|l| l.contains("_adb-tls-connect") || l.contains("_adb._tcp"))
        .filter_map(|l| l.split_whitespace().last())
        .filter_map(parse_adb_endpoint)
        .collect()
}

async fn probe(ip: Ipv4Addr) -> Option<String> {
    let addr = SocketAddr::from((ip, PORT));
    matches!(
        timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
    .then(|| addr.to_string())
}

/// Wireless-debugging devices (`_adb-tls-connect._tcp` and `_adb._tcp`) that
/// `adb` discovers via mDNS.
async fn mdns(path_env: Option<&str>) -> Vec<String> {
    let Ok(adb_bin) = resolve_adb(path_env) else {
        return Vec::new();
    };
    let run = adb_command(&adb_bin, path_env)
        .args(["mdns", "services"])
        .kill_on_drop(true)
        .output();
    let Ok(Ok(out)) = timeout(MDNS_TIMEOUT, run).await else {
        return Vec::new();
    };
    parse_mdns_services(&String::from_utf8_lossy(&out.stdout))
}

/// Scans the network using `app.shell.state()` `PATH` and data directory.
pub async fn find_in(app: &App) -> Result<i32> {
    find_with_path(app.paths.data_dir(), app.shell.state().var("PATH")).await
}

/// Scans the network using an explicit `PATH` for `adb mDNS` discovery.
pub async fn find_with_path(data_dir: &Path, path_env: Option<&str>) -> Result<i32> {
    let (ip, netmask) = local_network().await?;
    let (network, prefix, all) = hosts(ip, netmask);
    println!("Scanning {network}/{prefix} port {PORT} with {WORKERS} workers and adb mDNS...");
    let mut set: JoinSet<Vec<String>> = JoinSet::new();
    for w in 0..WORKERS {
        let shard: Vec<Ipv4Addr> = all
            .iter()
            .skip(usize::from(w))
            .step_by(usize::from(WORKERS))
            .copied()
            .collect();
        set.spawn(async move {
            let mut res = Vec::new();
            for chunk in shard.chunks(16) {
                let mut probes: JoinSet<Option<String>> = JoinSet::new();
                for &h in chunk {
                    probes.spawn(probe(h));
                }
                while let Some(r) = probes.join_next().await {
                    res.extend(r.ok().flatten());
                }
            }
            res
        });
    }
    let path_owned = path_env.map(str::to_owned);
    set.spawn(async move { mdns(path_owned.as_deref()).await });
    let mut found = BTreeSet::new();
    while let Some(r) = set.join_next().await {
        found.extend(r.unwrap_or_default());
    }
    if found.is_empty() {
        println!("No ADB devices found. Enable `adb tcpip {PORT}` or wireless debugging.");
    } else {
        for (i, d) in found.iter().enumerate() {
            println!("  {}) {d}", i + 1);
        }
    }
    let dir = data_dir.to_path_buf();
    let cache = cache_path(data_dir);
    let content = found.iter().cloned().collect::<Vec<_>>().join("\n");
    tokio::task::spawn_blocking(move || -> Result<()> {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&cache, content).context("cannot save the scan result")
    })
    .await
    .context("cache write task panicked")??;
    Ok(i32::from(found.is_empty()))
}

fn cache_is_stale(path: &Path, now: SystemTime) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return true;
    };
    let Ok(modified) = meta.modified() else {
        return true;
    };
    now.duration_since(modified)
        .is_ok_and(|age| age > CACHE_MAX_AGE)
}

async fn run_adb_connect(target: &str, path_env: Option<&str>) -> Result<i32> {
    let adb_bin = resolve_adb(path_env)?;
    let status = adb_command(&adb_bin, path_env)
        .args(["connect", target])
        .status()
        .await
        .with_context(|| format!("cannot run `{}`", adb_bin.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// Runs `adb pair <target> <code>` using `path_env` to locate `adb`.
pub async fn pair_with_path(target: &str, code: &str, path_env: Option<&str>) -> Result<i32> {
    let endpoint = parse_adb_endpoint(target)
        .with_context(|| format!("invalid pairing address `{target}`; expected <ip:port>"))?;
    let code = code.trim();
    if code.is_empty() {
        bail!("pairing code cannot be empty");
    }
    let adb_bin = resolve_adb(path_env)?;
    let status = adb_command(&adb_bin, path_env)
        .args(["pair", &endpoint, code])
        .status()
        .await
        .with_context(|| format!("cannot run `{}`", adb_bin.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// Connects or pairs using `app.shell.state()` `PATH` and optional arguments
/// (`--rescan`, device index, `<ip:port>`, or `pair <ip:port> <code>`).
pub async fn connect_in(app: &App, args: &[String]) -> Result<i32> {
    connect_with_args(app.paths.data_dir(), app.shell.state().var("PATH"), args).await
}

/// Connects or pairs with explicit `PATH` and optional arguments (`--rescan`,
/// device index, `<ip:port>`, or `pair <ip:port> <code>`).
pub async fn connect_with_args(
    data_dir: &Path,
    path_env: Option<&str>,
    args: &[String],
) -> Result<i32> {
    if args.first().is_some_and(|a| a == "pair") {
        let [_, target, code] = args else {
            bail!("usage: adb-connect pair <ip:port> <code>");
        };
        return pair_with_path(target, code, path_env).await;
    }

    let mut force_rescan = false;
    let mut positional: Vec<&str> = Vec::new();
    for a in args {
        match a.as_str() {
            "--rescan" | "-r" => force_rescan = true,
            other => positional.push(other),
        }
    }
    if positional.len() > 1 {
        bail!(
            "too many arguments; use `--rescan`, a device index, `<ip:port>`, or `pair <ip:port> <code>`"
        );
    }

    if let Some(&arg) = positional.first()
        && let Some(endpoint) = parse_adb_endpoint(arg)
    {
        return run_adb_connect(&endpoint, path_env).await;
    }

    let path = cache_path(data_dir);
    if force_rescan || cache_is_stale(&path, SystemTime::now()) {
        find_with_path(data_dir, path_env).await?;
    }

    let path_for_read = path.clone();
    let list: Vec<String> = tokio::task::spawn_blocking(move || {
        std::fs::read_to_string(&path_for_read)
            .unwrap_or_default()
            .lines()
            .filter_map(parse_adb_endpoint)
            .collect()
    })
    .await
    .context("cache read task panicked")?;

    if list.is_empty() {
        bail!("no devices found; run `adb-find` first");
    }

    let target = if let Some(&arg) = positional.first() {
        let Some(chosen) = arg
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| list.get(n))
        else {
            bail!(
                "invalid device selector `{arg}`; expected 1-{} or <ip:port>",
                list.len()
            );
        };
        chosen.clone()
    } else {
        for (i, d) in list.iter().enumerate() {
            println!("  {}) {d}", i + 1);
        }
        let count = list.len();
        let line = tokio::task::spawn_blocking(move || -> io::Result<String> {
            print!("Connect to [1-{count}]: ");
            io::stdout().flush()?;
            let mut line = String::new();
            io::stdin().lock().read_line(&mut line)?;
            Ok(line)
        })
        .await
        .context("prompt task panicked")??;
        let trimmed = line.trim();
        if let Some(endpoint) = parse_adb_endpoint(trimmed) {
            endpoint
        } else {
            let Some(chosen) = trimmed
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| list.get(n))
            else {
                bail!("invalid choice: {trimmed}");
            };
            chosen.clone()
        }
    };

    run_adb_connect(&target, path_env).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_lan_interface_over_vpn_utun_and_cgnat() {
        let sample = "\
lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384
\tinet 127.0.0.1 netmask 0xff000000
utun4: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1280
\tinet 100.64.10.2 --> 100.64.10.2 netmask 0xffffffff
utun5: flags=8051<UP,RUNNING,MULTICAST> mtu 1420
\tinet 100.100.1.5 netmask 0xffffff00
en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
\tinet 192.168.1.42 netmask 0xffffff80 broadcast 192.168.1.127
";
        let ifaces = parse_ifconfig_ipv4(sample);
        assert_eq!(
            select_lan_interface(&ifaces),
            Some((Ipv4Addr::new(192, 168, 1, 42), 0xFFFF_FF80))
        );
    }

    #[test]
    fn hosts_respects_narrow_subnets_and_caps_wide_subnets() {
        let (net, prefix, list) = hosts(Ipv4Addr::new(192, 168, 1, 10), 0xFFFF_FF80);
        assert_eq!(net, Ipv4Addr::new(192, 168, 1, 0));
        assert_eq!(prefix, 25);
        assert_eq!(list.len(), 125); // 1..=126 minus .10
        assert!(!list.contains(&Ipv4Addr::new(192, 168, 1, 10)));
        assert!(!list.contains(&Ipv4Addr::new(192, 168, 1, 127)));

        let (net24, prefix24, list24) = hosts(Ipv4Addr::new(10, 0, 5, 20), 0xFFFF_0000);
        assert_eq!(net24, Ipv4Addr::new(10, 0, 5, 0));
        assert_eq!(prefix24, 24);
        assert_eq!(list24.len(), 253);
    }

    #[test]
    fn parses_mdns_both_service_types_and_strips_ipv6_scope() {
        let out = "\
List of discovered mdns services
adb-111\t_adb-tls-connect._tcp\t192.168.1.50:37123
adb-222\t_adb._tcp\t192.168.1.51:5555
adb-333\t_adb-tls-connect._tcp\t[fe80::1234:5678%en0]:41234
adb-444\t_adb-tls-connect._tcp\tfe80::abcd%en0:41235
adb-bad\t_other._tcp\t192.168.1.99:9999
";
        assert_eq!(
            parse_mdns_services(out),
            vec![
                "192.168.1.50:37123",
                "192.168.1.51:5555",
                "[fe80::1234:5678]:41234",
                "[fe80::abcd]:41235",
            ]
        );
    }

    #[test]
    fn missing_adb_reports_clear_error() {
        let err = resolve_adb(Some("")).expect_err("empty PATH should not find adb");
        let msg = err.to_string();
        assert!(msg.contains("adb"), "{msg}");
        assert!(msg.contains("PATH"), "{msg}");
    }
}
