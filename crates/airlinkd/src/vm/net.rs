//! Addresses, tunnels and firewall of virtual machines. Every machine has a network device of its own and the
//! node routes between them, so machines never share a network segment and cannot take over foreign addresses.

use super::host::{exec, found, outside};
use super::{dev, uid};
use crate::app::App;
use airlink_proto::{VmHost, VmSpec, VmTunnel};
use std::collections::HashSet;
use std::fmt::Write;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const RULE_MAIN: &str = "7700";
const RULE_TUNNEL: &str = "7701";

pub async fn ip(args: &[&str]) -> anyhow::Result<String> {
    exec("ip", args, None, 15).await
}
fn family(a: &str) -> &'static str {
    if a.contains(':') { "-6" } else { "-4" }
}
pub fn sysctl(path: &str, v: &str) {
    let p = format!("/proc/sys/net/{path}");
    if std::fs::read_to_string(&p).is_ok_and(|o| o.trim() == v) {
        return;
    }
    if let Err(e) = std::fs::write(&p, v) {
        tracing::debug!("{p}: {e}");
    }
}
pub fn tunnel_name(n: u32) -> String {
    format!("wgal{n}")
}
/// Reports are for people, but come from the panel. Only plain addresses get into rules and commands.
pub fn net(c: &str) -> Option<ipnet::IpNet> {
    c.parse::<ipnet::IpNet>().ok().or_else(|| c.parse::<IpAddr>().ok().map(Into::into)).map(|n| n.trunc())
}

pub fn ruleset(host: &VmHost, all: &[VmSpec]) -> String {
    let mut s =
        String::from("table inet airlink_vm\ndelete table inet airlink_vm\ntable inet airlink_vm {\n");
    let mut fwd = String::new();
    let mut dnat = String::new();
    for v in all {
        let d = dev(v);
        let fw = v.firewall.clone().unwrap_or_default();
        let ips: Vec<IpAddr> = v.addresses.iter().filter_map(|a| a.ip.parse().ok()).collect();
        let set = |v4: bool| {
            ips.iter().filter(|i| i.is_ipv4() == v4).map(ToString::to_string).collect::<Vec<_>>().join(", ")
        };
        let _ = writeln!(s, "  chain {d}_in {{");
        if fw.only_open {
            // Set by the administrator together with the name of the machine. Nothing can widen it.
            for o in &fw.open {
                let p = if o.protocol == "udp" { "udp" } else { "tcp" };
                let _ = writeln!(s, "    {p} dport {} goto {d}_rules", o.port);
            }
            s += "    meta l4proto { icmp, icmpv6 } limit rate 20/second accept\n    drop\n";
        } else {
            let _ = writeln!(s, "    goto {d}_rules");
        }
        let _ = writeln!(s, "  }}\n  chain {d}_rules {{");
        chain(&mut s, v, "in");
        // Without these messages connections hang when a packet is too large, and IPv6 does not work at all.
        s += "    icmp type destination-unreachable accept\n    icmpv6 type { destination-unreachable, packet-too-big, time-exceeded, parameter-problem } accept\n";
        let _ = writeln!(s, "    {}\n  }}\n  chain {d}_out {{", if fw.deny_in { "drop" } else { "accept" });
        for (v4, key) in [(true, "ip"), (false, "ip6")] {
            let l = set(v4);
            if l.is_empty() {
                let _ = writeln!(s, "    meta nfproto {} drop", if v4 { "ipv4" } else { "ipv6" });
            } else {
                let _ = writeln!(s, "    {key} saddr != {{ {l} }} drop");
            }
        }
        s += "    ct state established,related accept\n";
        if fw.block_mail {
            s += "    tcp dport 25 reject with tcp reset\n";
        }
        chain(&mut s, v, "out");
        let _ = writeln!(s, "    {}\n  }}", if fw.deny_out { "drop" } else { "return" });
        let _ = writeln!(fwd, "    iifname \"{d}\" jump {d}_out");
        let _ = writeln!(fwd, "    oifname \"{d}\" ct state new,untracked goto {d}_in");
        if let Some(to) = ips.iter().find(|i| i.is_ipv4()) {
            for f in &v.forwards {
                let p = if f.protocol == "udp" { "udp" } else { "tcp" };
                let _ = writeln!(
                    dnat,
                    "    meta nfproto ipv4 fib daddr type local {p} dport {} dnat ip to {to}:{}",
                    f.port, f.target
                );
            }
        }
    }
    s += "  chain forward {\n    type filter hook forward priority -5; policy accept;\n";
    // Before everything else, so open connections end as well.
    for d in all.iter().filter(|v| v.network_off).map(dev) {
        let _ = writeln!(s, "    iifname \"{d}\" drop\n    oifname \"{d}\" drop");
    }
    s += "    iifname != \"alv*\" oifname \"alv*\" ct state established,related accept\n";
    s += &fwd;
    s += "  }\n  chain prerouting {\n    type nat hook prerouting priority dstnat; policy accept;\n";
    s += &dnat;
    s += "  }\n  chain postrouting {\n    type nat hook postrouting priority srcnat; policy accept;\n";
    for n in host.networks.iter().filter(|n| n.nat) {
        if let Some(ipnet::IpNet::V4(c)) = net(&n.cidr) {
            let _ = writeln!(s, "    ip saddr {c} oifname != \"al*\" masquerade");
        }
    }
    s += "  }\n";
    s += &guard(host);
    s += "}\n";
    s
}
/// Keeps machines away from the line of this node. These chains only take traffic away and look at every packet, so
/// nothing that another chain allows, no missing route and no old connection leads around them.
fn guard(host: &VmHost) -> String {
    let mut s = String::from(
        "  chain guard {\n    type filter hook forward priority -6; policy accept;\n    oifname \"wgal*\" tcp flags & (syn | rst) == syn tcp option maxseg size set rt mtu\n",
    );
    let mut ways = vec![crate::tunnel::UP.to_owned()];
    for n in host.networks.iter().filter(|n| n.tunnel > 0) {
        let d = tunnel_name(n.tunnel);
        if let Some(c) = net(&n.cidr) {
            let k = if matches!(c, ipnet::IpNet::V4(_)) { "ip" } else { "ip6" };
            let _ = writeln!(
                s,
                "    iifname \"alv*\" {k} saddr {c} oifname != \"alv*\" oifname != \"{d}\" reject with icmpx type admin-prohibited"
            );
        }
        if !ways.contains(&d) {
            ways.push(d);
        }
    }
    if host.only_tunnel {
        s += "    iifname \"alv*\" oifname \"alv*\" accept\n";
        for d in &ways {
            let _ = writeln!(s, "    iifname \"alv*\" oifname \"{d}\" accept");
            let _ = writeln!(s, "    iifname \"{d}\" oifname \"alv*\" accept");
        }
        s += "    iifname \"alv*\" reject with icmpx type admin-prohibited\n    oifname \"alv*\" drop\n  }\n";
        // Programs on the node, such as a name server or a proxy, would ask the internet over its own line.
        s += "  chain guard_node {\n    type filter hook input priority -6; policy accept;\n    iifname != \"alv*\" accept\n    ct state established,related accept\n    meta l4proto { icmp, icmpv6 } accept\n    drop\n  }\n";
    } else {
        s += "  }\n";
    }
    s
}
fn chain(s: &mut String, v: &VmSpec, direction: &str) {
    let Some(fw) = &v.firewall else { return };
    for r in fw.rules.iter().filter(|r| r.direction == direction) {
        let mut m = String::new();
        if !r.cidr.is_empty() {
            let Some(n) = net(&r.cidr) else { continue };
            let k = if matches!(n, ipnet::IpNet::V4(_)) { "ip" } else { "ip6" };
            let _ = write!(m, "{k} {} {n} ", if direction == "in" { "saddr" } else { "daddr" });
        }
        let ports = if r.from == 0 {
            String::new()
        } else if r.to > r.from {
            format!("th dport {}-{} ", r.from, r.to)
        } else {
            format!("th dport {} ", r.from)
        };
        m += &match r.protocol.as_str() {
            "tcp" | "udp" => format!("meta l4proto {} {ports}", r.protocol),
            "icmp" => "meta l4proto { icmp, icmpv6 } ".into(),
            _ if ports.is_empty() => String::new(),
            _ => format!("meta l4proto {{ tcp, udp }} {ports}"),
        };
        // Leaving is only half of the way: the rules of a receiving machine on this node come after this.
        let yes = if direction == "in" { "accept" } else { "return" };
        let _ = writeln!(s, "    {m}{}", if r.action == "allow" { yes } else { "drop" });
    }
}
pub async fn rules_now(app: &Arc<App>) -> anyhow::Result<()> {
    let text = ruleset(&app.vms.host(), &super::running(app));
    exec("nft", &["-f", "-"], Some(text.as_bytes()), 20).await.map(drop)
}
pub async fn rules(app: &Arc<App>) {
    let r = rules_now(app).await;
    app.vms.problem(r.err().map(|e| e.to_string()), "firewall");
}

/// Device, addresses and routes of one machine. Without its rules a machine must not run, so errors are final.
pub async fn up(app: &Arc<App>, v: &VmSpec) -> anyhow::Result<()> {
    let d = dev(v);
    let user = uid(v).to_string();
    let _ = ip(&["link", "del", &d]).await;
    // Rules first: there is never a moment in which the machine is reachable without them.
    rules_now(app).await?;
    outside("ip", &["tuntap", "add", "dev", &d, "mode", "tap", "user", &user, "group", &user], 20).await?;
    sysctl(&format!("ipv6/conf/{d}/accept_ra"), "0");
    sysctl(&format!("ipv6/conf/{d}/addr_gen_mode"), "1");
    sysctl(&format!("ipv4/conf/{d}/proxy_arp"), "1");
    sysctl(&format!("ipv4/conf/{d}/rp_filter"), "1");
    sysctl(&format!("ipv4/neigh/{d}/proxy_delay"), "0");
    ip(&["link", "set", &d, "up"]).await?;
    ip(&["-6", "addr", "replace", "fe80::1/64", "dev", &d, "nodad"]).await.ok();
    let mut gates = HashSet::new();
    for a in &v.addresses {
        let (Ok(i), f) = (a.ip.parse::<IpAddr>(), family(&a.ip)) else { continue };
        if let Ok(g) = a.gateway.parse::<IpAddr>()
            && g.is_ipv4()
            && gates.insert(g)
        {
            ip(&["addr", "replace", &format!("{g}/32"), "dev", &d]).await?;
        }
        let host = format!("{i}/{}", if i.is_ipv4() { 32 } else { 128 });
        ip(&[f, "route", "replace", &host, "dev", &d]).await?;
    }
    limit(app, v).await;
    crate::traffic::count(app, &v.id, &d);
    Ok(())
}
async fn limit(app: &App, v: &VmSpec) {
    let r = crate::net::bandwidth(&dev(v), v.network_bps).await;
    app.vms.problem(r.err(), &format!("bandwidth {}", v.name));
}
pub async fn down(app: &App, v: &VmSpec) {
    crate::traffic::finish(app, &v.id, &dev(v));
    let _ = ip(&["link", "del", &dev(v)]).await;
}

fn devices(prefix: &str) -> HashSet<String> {
    std::fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| {
            n.strip_prefix(prefix).is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect()
}
/// Brings everything in line with the wanted state.
pub async fn apply(app: &Arc<App>) {
    let h = app.vms.host();
    if !h.enabled {
        for d in devices("wgal").into_iter().chain(devices("alv")) {
            let _ = ip(&["link", "del", &d]).await;
        }
        clear_rules().await;
        crate::tunnel::refresh(app).await;
        let _ = exec("nft", &["-f", "-"], Some(b"table inet airlink_vm\ndelete table inet airlink_vm\n"), 20)
            .await;
        return;
    }
    forwarding();
    keep(app).await;
    for d in devices("wgal") {
        if !h.tunnels.iter().any(|t| tunnel_name(t.number) == d) {
            let _ = ip(&["link", "del", &d]).await;
        }
    }
    for t in &h.tunnels {
        let r = tunnel(&tunnel_name(t.number), t).await;
        if r.as_ref().is_err_and(|e| e.to_string().starts_with("wireguard_missing")) {
            get_wireguard(app);
        }
        app.vms.problem(r.err().map(|e| e.to_string()), &format!("tunnel {}", t.number));
    }
    let r = source_rules(&h).await;
    app.vms.problem(r.err().map(|e| e.to_string()), "routes");
    let r = announce(&h).await;
    app.vms.problem(r.err().map(|e| e.to_string()), "announce");
    let on = super::running(app);
    let mine: HashSet<_> = on.iter().map(dev).collect();
    for d in devices("alv").difference(&mine) {
        let _ = ip(&["link", "del", d]).await;
    }
    for v in &on {
        limit(app, v).await;
    }
    rules(app).await;
    // Private networks of machines follow the tunnel of the node.
    crate::tunnel::refresh(app).await;
}
fn forwarding() {
    sysctl("ipv4/ip_forward", "1");
    // A machine that forwards IPv6 ignores the addresses its provider announces, unless told otherwise.
    for e in std::fs::read_dir("/proc/sys/net/ipv6/conf").into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let f = format!("/proc/sys/net/ipv6/conf/{n}/accept_ra");
        if !n.starts_with("al") && std::fs::read_to_string(&f).is_ok_and(|v| v.trim() == "1") {
            sysctl(&format!("ipv6/conf/{n}/accept_ra"), "2");
        }
    }
    sysctl("ipv6/conf/all/forwarding", "1");
}
/// Docker drops forwarded traffic it does not know. Our own tables decide about these devices.
pub async fn keep(app: &Arc<App>) {
    app.vms.problem(pass(&["alv+", "wgal+"]).await, "forwarding");
}
/// Returns what went wrong.
pub async fn pass(devices: &[&str]) -> Option<String> {
    let mut bad = None;
    for (cmd, wanted) in [("iptables", true), ("ip6tables", false)] {
        if !found(cmd) {
            continue;
        }
        let docker = exec(cmd, &["-w", "5", "-n", "-L", "DOCKER-USER"], None, 15).await.is_ok();
        let chain = if docker { "DOCKER-USER" } else { "FORWARD" };
        for d in devices {
            for way in ["-i", "-o"] {
                let rule = [way, d, "-j", "ACCEPT"];
                let args = |op: &'static str| [&["-w", "5", op, chain][..], &rule[..]].concat();
                if exec(cmd, &args("-C"), None, 15).await.is_err()
                    && let Err(e) = exec(cmd, &args("-I"), None, 15).await
                    && wanted
                {
                    bad = Some(e.to_string());
                }
            }
        }
    }
    bad
}
pub fn wg_config(t: &VmTunnel) -> String {
    // Line breaks in a value would start a new setting.
    let one = |v: &str| v.chars().filter(|c| !c.is_control()).collect::<String>();
    let mut s = format!("[Interface]\nPrivateKey = {}\n", one(&t.private_key));
    if t.listen_port > 0 {
        let _ = writeln!(s, "ListenPort = {}", t.listen_port);
    }
    for p in &t.peers {
        let _ = writeln!(s, "[Peer]\nPublicKey = {}", one(&p.public_key));
        if !p.preshared_key.is_empty() {
            let _ = writeln!(s, "PresharedKey = {}", one(&p.preshared_key));
        }
        if !p.endpoint.is_empty() {
            let _ = writeln!(s, "Endpoint = {}", one(&p.endpoint));
        }
        let nets: Vec<_> = p.allowed_ips.iter().filter_map(|n| net(n)).map(|n| n.to_string()).collect();
        let _ = writeln!(s, "AllowedIPs = {}", nets.join(", "));
        if p.keepalive > 0 {
            let _ = writeln!(s, "PersistentKeepalive = {}", p.keepalive);
        }
    }
    s
}
/// Installs WireGuard in the background, so nobody waits for it, and sets up the tunnels afterwards.
fn get_wireguard(app: &Arc<App>) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        let mut r = Ok(());
        // Another program may be installing something, or the network is not there yet.
        for wait in [0, 60, 600] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            r = super::host::wireguard().await;
            app.vms.problem(r.as_ref().err().map(|e| e.to_string()), "wireguard");
            if r.is_ok() {
                break;
            }
        }
        BUSY.store(false, Ordering::SeqCst);
        if r.is_ok() {
            let again: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
                let _l = app.vms.net.lock().await;
                apply(&app).await;
            });
            again.await;
        }
    });
}
/// An address with its network. Without one it stands alone.
pub fn whole(a: &str) -> Option<ipnet::IpNet> {
    a.parse().ok().or_else(|| a.parse::<IpAddr>().ok().map(Into::into))
}
pub async fn tunnel(d: &str, t: &VmTunnel) -> anyhow::Result<()> {
    anyhow::ensure!(found("wg"), "wireguard_missing: the node is installing WireGuard now");
    if !std::path::Path::new("/sys/class/net").join(d).exists()
        && let Err(e) = ip(&["link", "add", d, "type", "wireguard"]).await
    {
        // Kernels without the module can use the program instead.
        anyhow::ensure!(
            found("wireguard-go"),
            "wireguard_missing: the node is installing WireGuard now ({e})"
        );
        outside("wireguard-go", &[d], 20).await?;
    }
    // `syncconf` leaves connections alone that did not change.
    exec("wg", &["syncconf", d, "/dev/stdin"], Some(wg_config(t).as_bytes()), 20).await?;
    ip(&["link", "set", d, "mtu", &t.mtu.clamp(1280, 9000).to_string(), "up"]).await?;
    // Packets of the whole internet arrive here while the way back may look different to the kernel.
    sysctl(&format!("ipv4/conf/{d}/rp_filter"), "2");
    let own: Vec<_> = t.addresses.iter().filter_map(|a| whole(a)).collect();
    // An address that now belongs to a machine must not stay here, or the node would answer in its place.
    for f in ["-4", "-6"] {
        let text = ip(&[f, "-o", "addr", "show", "dev", d, "scope", "global"]).await.unwrap_or_default();
        for old in text.lines().filter_map(|l| l.split_whitespace().nth(3)) {
            if whole(old).is_some_and(|o| !own.contains(&o)) {
                let _ = ip(&[f, "addr", "del", old, "dev", d]).await;
            }
        }
    }
    // One broken address must not take the others with it.
    let mut bad = None;
    for a in &own {
        if let Err(e) = ip(&["addr", "replace", &a.to_string(), "dev", d]).await {
            bad = Some(anyhow::anyhow!("{a}: {e}"));
        }
    }
    for r in &t.routes {
        if let Some(n) = net(r)
            && let Err(e) = ip(&[family(r), "route", "replace", &n.to_string(), "dev", d]).await
        {
            bad = Some(anyhow::anyhow!("{n}: {e}"));
        }
    }
    bad.map_or(Ok(()), Err)
}
async fn clear_rules() {
    for f in ["-4", "-6"] {
        for p in [RULE_MAIN, RULE_TUNNEL] {
            for _ in 0..200 {
                if ip(&[f, "rule", "del", "priority", p]).await.is_err() {
                    break;
                }
            }
        }
    }
}
/// Traffic of machines whose addresses come through a tunnel has to leave through the same tunnel.
async fn source_rules(h: &VmHost) -> anyhow::Result<()> {
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let list: Vec<_> = h
        .networks
        .iter()
        .filter(|n| n.tunnel > 0)
        .filter_map(|n| Some((net(&n.cidr)?.to_string(), n.tunnel)))
        .collect();
    for n in list.iter().map(|l| l.1).collect::<HashSet<_>>() {
        let (table, d) = ((7700 + n).to_string(), tunnel_name(n));
        for f in ["-4", "-6"] {
            let r = ip(&[f, "route", "replace", "default", "dev", &d, "table", &table]).await;
            if f == "-4" {
                r?;
            }
        }
    }
    let now = format!("{list:?} {:?}", h.networks.iter().map(|n| &n.cidr).collect::<Vec<_>>());
    if *LAST.lock().unwrap_or_else(|e| e.into_inner()) == now {
        return Ok(());
    }
    clear_rules().await;
    let mut bad = None;
    for (c, n) in &list {
        let table = (7700 + n).to_string();
        let f = family(c);
        // Other machines of this node are reached directly. Everything else, the network of the node included,
        // goes through the tunnel.
        let near: Vec<_> = h
            .networks
            .iter()
            .filter_map(|m| net(&m.cidr))
            .map(|m| m.to_string())
            .filter(|m| family(m) == f)
            .collect();
        let mut made = vec![];
        for m in &near {
            made.push(
                ip(&[f, "rule", "add", "from", c, "to", m, "priority", RULE_MAIN, "lookup", "main"]).await,
            );
        }
        made.push(ip(&[f, "rule", "add", "from", c, "priority", RULE_TUNNEL, "lookup", &table]).await);
        // One broken network must not take the others with it.
        for r in made {
            if let Err(e) = r {
                bad = Some(anyhow::anyhow!("{c}: {e}"));
            }
        }
    }
    if let Some(e) = bad {
        return Err(e);
    }
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = now;
    Ok(())
}
/// Answers for addresses that the provider expects directly on the network of this node.
async fn announce(h: &VmHost) -> anyhow::Result<()> {
    static LAST: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(vec![]);
    let mut now = vec![];
    for f in ["-4", "-6"] {
        let ips: Vec<_> =
            h.announce.iter().filter(|a| a.parse::<IpAddr>().is_ok() && family(a) == f).cloned().collect();
        if ips.is_empty() {
            continue;
        }
        let r: serde_json::Value =
            serde_json::from_str(&ip(&["-j", f, "route", "show", "default"]).await?).unwrap_or_default();
        let Some(d) = r[0]["dev"].as_str() else {
            anyhow::bail!(
                "no_uplink: this node has no default route for {}",
                if f == "-4" { "IPv4" } else { "IPv6" }
            )
        };
        if f == "-6" {
            sysctl(&format!("ipv6/conf/{d}/proxy_ndp"), "1");
        }
        now.extend(ips.into_iter().map(|i| (i, d.to_owned())));
    }
    let old = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for (i, d) in old.iter().filter(|o| !now.contains(o)) {
        let _ = ip(&[family(i), "neigh", "del", "proxy", i, "dev", d]).await;
    }
    for (i, d) in &now {
        ip(&[family(i), "neigh", "replace", "proxy", i, "dev", d]).await?;
    }
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = now;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use airlink_proto::*;
    fn vm() -> VmSpec {
        VmSpec {
            number: 7,
            addresses: vec![
                VmAddress { ip: "203.0.113.9".into(), gateway: "203.0.113.1".into() },
                VmAddress { ip: "2001:db8::9".into(), gateway: "fe80::1".into() },
            ],
            forwards: vec![VmForward { protocol: "tcp".into(), port: 2201, target: 22 }],
            firewall: Some(VmFirewall {
                deny_in: true,
                only_open: true,
                open: vec![VmOpen { protocol: "tcp".into(), port: 22 }],
                block_mail: true,
                rules: vec![
                    VmRule {
                        direction: "in".into(),
                        action: "allow".into(),
                        protocol: "tcp".into(),
                        cidr: String::new(),
                        from: 1,
                        to: 65535,
                    },
                    VmRule {
                        direction: "in".into(),
                        action: "allow".into(),
                        protocol: "tcp".into(),
                        cidr: "evil; accept".into(),
                        from: 80,
                        to: 80,
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    #[test]
    fn a_lock_comes_before_the_rules_of_the_user() {
        let s = ruleset(&VmHost::default(), &[vm()]);
        let part = &s[s.find("chain alv7_in").unwrap()..s.find("chain alv7_rules").unwrap()];
        assert!(part.contains("tcp dport 22 goto alv7_rules") && part.contains("\n    drop\n"));
        assert!(!part.contains("65535"));
    }
    #[test]
    fn a_machine_without_traffic_left_is_cut_off_first() {
        let s = ruleset(&VmHost::default(), &[VmSpec { network_off: true, ..vm() }]);
        let part = &s[s.find("chain forward").unwrap()..];
        assert!(part.find("oifname \"alv7\" drop").unwrap() < part.find("ct state established").unwrap());
        assert!(part.contains("iifname \"alv7\" drop"));
        assert!(!ruleset(&VmHost::default(), &[vm()]).contains("\"alv7\" drop"));
    }
    #[test]
    fn foreign_senders_and_broken_rules_never_pass() {
        let s = ruleset(&VmHost::default(), &[vm()]);
        assert!(
            s.contains("ip saddr != { 203.0.113.9 } drop") && s.contains("ip6 saddr != { 2001:db8::9 } drop")
        );
        assert!(!s.contains("evil"));
        let mut v = vm();
        v.addresses.pop();
        assert!(ruleset(&VmHost::default(), &[v]).contains("meta nfproto ipv6 drop"));
    }
    #[test]
    fn machines_can_be_kept_off_the_line_of_the_node() {
        let mut h = VmHost {
            networks: vec![
                VmNetwork { number: 1, nat: true, cidr: "10.99.0.0/22".into(), tunnel: 0 },
                VmNetwork { number: 2, nat: true, cidr: "10.98.0.0/24".into(), tunnel: 4 },
            ],
            ..Default::default()
        };
        let s = ruleset(&h, &[vm()]);
        // A network with a tunnel never falls back. Others are free until the switch is on.
        assert!(s.contains("ip saddr 10.98.0.0/24 oifname != \"alv*\" oifname != \"wgal4\" reject"));
        assert!(!s.contains("guard_node") && !s.contains("oifname \"alv*\" drop"));
        h.only_tunnel = true;
        let s = ruleset(&h, &[vm()]);
        let g = &s[s.find("chain guard {").unwrap()..];
        assert!(g.contains("iifname \"alv*\" oifname \"wgal4\" accept"));
        assert!(g.contains("iifname \"alv*\" reject") && g.contains("oifname \"alv*\" drop"));
        assert!(g.contains("chain guard_node"));
    }
    #[test]
    fn settings_cannot_be_smuggled_into_a_tunnel() {
        let t = VmTunnel {
            private_key: "abc\nPostUp = rm".into(),
            peers: vec![VmTunnelPeer {
                public_key: "k".into(),
                allowed_ips: vec!["0.0.0.0/0".into(), "x\ny".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let c = wg_config(&t);
        assert!(c.lines().all(|l| !l.starts_with("PostUp")) && c.contains("AllowedIPs = 0.0.0.0/0\n"));
    }
}
