//! Firewall and bandwidth limits. All rules live in a table of our own and are replaced atomically.

use crate::app::App;
use airlink_proto::ServerSpec;
use std::fmt::Write;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub struct Rules<'a> {
    pub bridge: String,
    pub spec: &'a ServerSpec,
}
const PRIVATE4: &str =
    "0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 198.18.0.0/15";

pub fn ruleset(servers: &[Rules<'_>], allow_nets: &[String], host_ports: &[u16]) -> String {
    let mut s = String::from("table inet airlink\ndelete table inet airlink\ntable inet airlink {\n");
    let mut jumps = String::new();
    let off = |r: &&Rules<'_>| r.spec.limits.as_ref().is_some_and(|l| l.network_off);
    for r in servers.iter().filter(off) {
        let _ = writeln!(jumps, "    iifname \"{0}\" drop\n    oifname \"{0}\" drop", r.bridge);
    }
    for r in servers.iter().filter(|r| !r.spec.firewall.is_empty()) {
        let _ = writeln!(s, "  chain {} {{", r.bridge);
        for f in &r.spec.firewall {
            let mut m = String::new();
            if let Ok(n) = f.cidr.parse::<ipnet::IpNet>() {
                if n.prefix_len() > 0 {
                    let _ = write!(
                        m,
                        "{} saddr {} ",
                        if matches!(n, ipnet::IpNet::V4(_)) { "ip" } else { "ip6" },
                        n.trunc()
                    );
                } else {
                    let _ = write!(
                        m,
                        "meta nfproto {} ",
                        if matches!(n, ipnet::IpNet::V4(_)) { "ipv4" } else { "ipv6" }
                    );
                }
            } else if !f.cidr.is_empty() {
                continue;
            }
            let proto = match f.protocol.as_str() {
                "tcp" => "tcp",
                "udp" => "udp",
                _ => "{ tcp, udp }",
            };
            let _ = write!(m, "meta l4proto {proto} ");
            if f.port > 0 {
                let _ = write!(m, "th dport {} ", f.port);
            }
            let _ = writeln!(s, "    {m}{}", if f.action == "allow" { "return" } else { "drop" });
        }
        s += "  }\n";
        let _ = writeln!(jumps, "    oifname \"{0}\" ct state new jump {0}", r.bridge);
    }
    // Up to Docker 28, containers reach published ports through a program on the host instead of a redirect. Such
    // traffic never passes the forward chain with its real sender, so the rules of the servers apply here too.
    s += "  chain input {\n    type filter hook input priority -10; policy accept;\n    iifname \"lo\" accept\n";
    for r in servers.iter().filter(off) {
        for p in &r.spec.ports {
            let Some(to) = published(p) else { continue };
            let _ = writeln!(s, "    {to} drop");
        }
    }
    s += "    ct state established,related accept\n";
    for r in servers {
        for p in &r.spec.ports {
            let Some(to) = published(p) else { continue };
            if !r.spec.firewall.is_empty() {
                let _ = writeln!(s, "    {to} jump {}", r.bridge);
            }
            let _ = writeln!(s, "    iifname \"al*\" {to} accept");
        }
    }
    s += "    iifname != \"al*\" accept\n    icmp type echo-request accept\n    meta l4proto 58 accept\n";
    if !host_ports.is_empty() {
        let p = host_ports.iter().map(u16::to_string).collect::<Vec<_>>().join(", ");
        let _ = writeln!(s, "    meta l4proto {{ tcp, udp }} th dport {{ {p} }} accept");
    }
    s += "    drop\n  }\n";
    s += "  chain forward {\n    type filter hook forward priority -10; policy accept;\n";
    s += &jumps;
    s += "    iifname != \"al*\" accept\n    ct state established,related accept\n";
    // Published ports of other servers are fine, their private addresses are not.
    s += "    ct status dnat accept\n";
    for n in allow_nets {
        if let Ok(n) = n.parse::<ipnet::IpNet>() {
            let _ = writeln!(
                s,
                "    {} daddr {n} accept",
                if matches!(n, ipnet::IpNet::V4(_)) { "ip" } else { "ip6" }
            );
        }
    }
    let _ = writeln!(
        s,
        "    ip daddr {{ {PRIVATE4} }} drop\n    ip6 daddr {{ fc00::/7, fe80::/10 }} drop\n  }}\n}}"
    );
    s
}
/// Matches what is sent to a port of a server at this machine.
fn published(p: &airlink_proto::Port) -> Option<String> {
    let to = match p.ip.parse::<std::net::IpAddr>().ok()? {
        ip if ip.is_unspecified() => String::new(),
        ip => format!("{} daddr {ip} ", if ip.is_ipv4() { "ip" } else { "ip6" }),
    };
    Some(format!("{to}{} dport {}", if p.protocol == "udp" { "udp" } else { "tcp" }, p.port))
}
/// The rules live in one table, so only one daemon on a machine may write it. The lock ends with the process.
fn owns_table() -> bool {
    static LOCK: std::sync::OnceLock<Option<std::fs::File>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| {
        let f = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open("/run/airlink-firewall.lock")
            .ok()?;
        f.try_lock().ok().map(|()| f)
    })
    .is_some()
}
pub async fn apply(app: &Arc<App>) {
    servers(app).await;
    // Ports of servers that arrive through the tunnel.
    crate::tunnel::refresh(app).await;
}
async fn servers(app: &Arc<App>) {
    if app.cfg.network.firewall && !owns_table() {
        app.warn(
            "firewall",
            "Another Airlink daemon on this machine manages the firewall, so the rules of these servers are not active."
                .into(),
        );
        return;
    }
    if !app.cfg.network.firewall {
        return;
    }
    let list = app.servers();
    let specs: Vec<_> = list.iter().map(|s| (s.net.bridge.clone(), s.spec())).collect();
    let text = ruleset(
        &specs.iter().map(|(b, s)| Rules { bridge: b.clone(), spec: s }).collect::<Vec<_>>(),
        &app.cfg.network.allow_networks,
        &app.cfg.network.allow_host_ports,
    );
    if let Err(e) = run("nft", &["-f", "-"], Some(&text)).await {
        app.warn("firewall", format!("Firewall rules are not active: {e}"));
    } else {
        app.clear_warning("firewall");
    }
}
pub async fn run(cmd: &str, args: &[&str], input: Option<&str>) -> Result<String, String> {
    let mut c = Command::new(cmd)
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("{cmd}: {e}"))?;
    if let (Some(t), Some(mut i)) = (input, c.stdin.take()) {
        let _ = i.write_all(t.as_bytes()).await;
    }
    let o = tokio::time::timeout(std::time::Duration::from_secs(20), c.wait_with_output())
        .await
        .map_err(|_| format!("{cmd} timed out"))?
        .map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        Err(format!("{cmd}: {}", String::from_utf8_lossy(&o.stderr).trim()))
    }
}
/// Limits both directions on the server's bridge.
pub async fn bandwidth(bridge: &str, bits: u64) -> Result<(), String> {
    if bits == 0 {
        let _ = run("tc", &["qdisc", "del", "dev", bridge, "root"], None).await;
        let _ = run("tc", &["qdisc", "del", "dev", bridge, "ingress"], None).await;
        return Ok(());
    }
    let rate = format!("{bits}bit");
    let burst = format!("{}b", (bits / 8 / 50).max(32_000));
    run(
        "tc",
        &[
            "qdisc", "replace", "dev", bridge, "root", "tbf", "rate", &rate, "burst", &burst, "latency",
            "100ms",
        ],
        None,
    )
    .await?;
    let _ = run("tc", &["qdisc", "add", "dev", bridge, "handle", "ffff:", "ingress"], None).await;
    // This way nothing can wait in a queue, what is too fast is dropped. With less than a quarter of a second of room
    // TCP stays far below the limit. The kernel hands over up to 64 KB at once, and the default is to drop those.
    let room = format!("{}b", (bits / 8 / 4).clamp(128_000, 1 << 30));
    run(
        "tc",
        &[
            "filter", "replace", "dev", bridge, "parent", "ffff:", "protocol", "all", "prio", "1", "u32",
            "match", "u32", "0", "0", "police", "rate", &rate, "burst", &room, "mtu", "66000", "drop",
            "flowid", ":1",
        ],
        None,
    )
    .await
    .map(drop)
}

/// The first 10.x.0.0/16 that this machine has no route into, so servers never collide with a VPN or other Docker networks.
pub fn free_subnet(routes: &str) -> Option<String> {
    let n = |s: &str| u32::from_str_radix(s, 16).ok().map(u32::from_be);
    let used: Vec<(u32, u32)> = routes
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<_> = l.split_whitespace().collect();
            Some((n(f.get(1)?)?, n(f.get(7)?)?))
        })
        .filter(|(_, mask)| *mask != 0)
        .collect();
    (213..=254)
        .chain(1..213)
        .map(|b: u32| (10 << 24) | (b << 16))
        .find(|net| {
            used.iter().all(|(d, m)| {
                let m = m & 0xffff_0000;
                d & m != net & m
            })
        })
        .map(|a| format!("{}/16", std::net::Ipv4Addr::from(a)))
}
#[cfg(test)]
mod tests {
    use super::*;
    use airlink_proto::FirewallRule;
    #[test]
    fn hostile_rules_cannot_inject() {
        let spec = ServerSpec {
            firewall: vec![
                FirewallRule {
                    action: "deny".into(),
                    cidr: "1.2.3.0/24; drop".into(),
                    port: 1,
                    protocol: "tcp".into(),
                },
                FirewallRule {
                    action: "allow".into(),
                    cidr: "1.2.3.4/32".into(),
                    port: 25565,
                    protocol: "x } drop".into(),
                },
            ],
            ..Default::default()
        };
        let t = ruleset(&[Rules { bridge: "alabc".into(), spec: &spec }], &[], &[]);
        assert!(!t.contains("; drop") && !t.contains("x }"));
        assert!(t.contains("ip saddr 1.2.3.4/32 meta l4proto { tcp, udp } th dport 25565 return"));
    }
    #[test]
    fn published_ports_follow_the_rules_of_their_server() {
        let port = |ip: &str| airlink_proto::Port {
            ip: ip.into(),
            port: 25565,
            protocol: "tcp".into(),
            ..Default::default()
        };
        let rule =
            FirewallRule { action: "deny".into(), cidr: "0.0.0.0/0".into(), port: 0, protocol: "".into() };
        let shut = ServerSpec {
            ports: vec![port("192.0.2.1"), port("x; accept")],
            firewall: vec![rule],
            ..Default::default()
        };
        let open = ServerSpec { ports: vec![port("0.0.0.0")], ..Default::default() };
        let t = ruleset(
            &[Rules { bridge: "alshut".into(), spec: &shut }, Rules { bridge: "alopen".into(), spec: &open }],
            &[],
            &[],
        );
        let input = &t[t.find("chain input").unwrap()..t.find("chain forward").unwrap()];
        let jump = input.find("ip daddr 192.0.2.1 tcp dport 25565 jump alshut").unwrap();
        assert!(jump < input.find("iifname \"al*\" ip daddr 192.0.2.1 tcp dport 25565 accept").unwrap());
        assert!(input.contains("    iifname \"al*\" tcp dport 25565 accept"));
        assert!(!t.contains("jump alopen") && !t.contains("x; accept"));
    }
    #[test]
    fn a_server_without_traffic_left_is_cut_off_first() {
        let spec = ServerSpec {
            limits: Some(airlink_proto::Limits { network_off: true, ..Default::default() }),
            ports: vec![airlink_proto::Port {
                ip: "0.0.0.0".into(),
                port: 25565,
                protocol: "tcp".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let on = ServerSpec { ports: spec.ports.clone(), ..Default::default() };
        let t = ruleset(
            &[Rules { bridge: "aloff".into(), spec: &spec }, Rules { bridge: "alon".into(), spec: &on }],
            &[],
            &[],
        );
        let (input, forward) = t.split_at(t.find("chain forward").unwrap());
        assert!(input.find("tcp dport 25565 drop").unwrap() < input.find("ct state established").unwrap());
        assert!(forward.find("iifname \"aloff\" drop").unwrap() < forward.find("accept\n").unwrap());
        assert!(forward.contains("oifname \"aloff\" drop") && !t.contains("\"alon\" drop"));
    }
    #[test]
    fn subnet_avoids_routes() {
        let head = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n";
        // 0.0.0.0/0 is the default route and does not count.
        assert_eq!(
            super::free_subnet(&format!("{head}eth0\t00000000\t010011AC\t0003\t0\t0\t0\t00000000\n"))
                .unwrap(),
            "10.213.0.0/16"
        );
        // 10.213.5.0/24 and 10.214.0.0/16
        assert_eq!(
            super::free_subnet(&format!(
                "{head}br0\t0005D50A\t0\t1\t0\t0\t0\t00FFFFFF\nwg0\t0000D60A\t0\t1\t0\t0\t0\t0000FFFF\n"
            ))
            .unwrap(),
            "10.215.0.0/16"
        );
        // 10.0.0.0/8 covers everything
        assert_eq!(super::free_subnet(&format!("{head}wg0\t0000000A\t0\t1\t0\t0\t0\t000000FF\n")), None);
    }
}
