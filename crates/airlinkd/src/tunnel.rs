//! Another way to the internet for the servers and the private machines of this node: a WireGuard tunnel to a node
//! with a public address, or to any other server. The same module also lends the line of this node to others.
//!
//! What uses the tunnel never falls back to the line of this node. The firewall is set before the routes, the
//! routes before the device, and what remains without a device leads nowhere.

use crate::app::App;
use crate::vm::host::exec;
use crate::vm::net::{ip, net, pass, sysctl, tunnel, whole};
use airlink_proto::{Message, SyncTunnel, TunnelGate, VmTunnel};
use ipnet::IpNet;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt::Write;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// Not "al…": those names belong to servers and machines.
pub const UP: &str = "wgaup";
pub const GATE: &str = "wgagw";
const TABLE: &str = "7699";
const RULE_LOCAL: &str = "7690";
const RULE_NEAR: &str = "7691";
const RULE_TUNNEL: &str = "7692";
/// Connections that came in over the line of this node are answered there.
const MARK: &str = "0xa10000";
const PRIVATE4: &str = "0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 198.18.0.0/15, 224.0.0.0/3";

#[derive(Default)]
pub struct Tunnel {
    want: RwLock<SyncTunnel>,
    lock: tokio::sync::Mutex<Active>,
    problem: Mutex<Option<String>>,
}
/// What is in place right now, so nothing is done twice.
#[derive(Default)]
struct Active {
    rules: String,
    routes: Option<Vec<Vec<String>>>,
}
impl Tunnel {
    fn want(&self) -> SyncTunnel {
        self.want.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn on(&self) -> bool {
        let w = self.want.read().unwrap_or_else(|e| e.into_inner());
        w.up.is_some() || w.gate.is_some()
    }
}

/// A server of this node: address of its container and its ports.
struct Inside {
    ip: Ipv4Addr,
    ports: Vec<(String, u16)>,
}
struct Around {
    servers: Vec<Inside>,
    subnet: String,
    /// Private networks of machines that have no tunnel of their own.
    machines: Vec<String>,
    /// Networks that are reached directly.
    near: Vec<String>,
    allowed: Vec<IpNet>,
    sftp: Option<u16>,
    busy: HashSet<(bool, u16)>,
}
fn around(app: &App) -> Around {
    let host = app.vms.host();
    let nets = if host.enabled { host.networks } else { vec![] };
    let v4 = |c: &str| net(c).filter(|n| matches!(n, IpNet::V4(_))).map(|n| n.to_string());
    let subnet = v4(&app.cfg.network.subnet).unwrap_or_default();
    let mut near = vec![subnet.clone()];
    near.extend(nets.iter().filter_map(|n| v4(&n.cidr)));
    near.extend(app.cfg.network.allow_networks.iter().filter_map(|n| v4(n)));
    near.sort();
    near.dedup();
    Around {
        servers: app
            .servers()
            .iter()
            .map(|s| Inside {
                ip: s.net.ip,
                ports: s
                    .spec()
                    .ports
                    .iter()
                    .filter_map(|p| Some((p.protocol.clone(), u16::try_from(p.port).ok()?)))
                    .collect(),
            })
            .collect(),
        subnet,
        machines: nets.iter().filter(|n| n.nat && n.tunnel == 0).filter_map(|n| v4(&n.cidr)).collect(),
        near,
        allowed: app.cfg.network.allow_networks.iter().filter_map(|n| net(n)).collect(),
        sftp: app.cfg.sftp.enabled.then(|| app.cfg.sftp.listen.rsplit(':').next()?.parse().ok()).flatten(),
        busy: listening(),
    }
}
/// Ports that programs on this machine listen on: (udp, port). They are never given to somebody else.
fn listening() -> HashSet<(bool, u16)> {
    let mut out = HashSet::new();
    for (f, udp) in [("tcp", false), ("tcp6", false), ("udp", true), ("udp6", true)] {
        let text = std::fs::read_to_string(format!("/proc/net/{f}")).unwrap_or_default();
        out.extend(parse_listening(&text, udp).into_iter().map(|p| (udp, p)));
    }
    out
}
fn parse_listening(text: &str, udp: bool) -> Vec<u16> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<_> = l.split_whitespace().collect();
            let port = u16::from_str_radix(f.get(1)?.rsplit(':').next()?, 16).ok()?;
            // Programs that only ask something over UDP look the same, but use ports from above.
            let open = if udp { *f.get(3)? == "07" && port < 32_768 } else { *f.get(3)? == "0A" };
            open.then_some(port)
        })
        .collect()
}
fn proto(p: &str) -> &'static str {
    if p == "udp" { "udp" } else { "tcp" }
}

fn ruleset(w: &SyncTunnel, a: &Around) -> String {
    let mut s = String::from(
        "table inet airlink_tunnel\ndelete table inet airlink_tunnel\ntable inet airlink_tunnel {\n",
    );
    if w.up.is_some() {
        up_rules(&mut s, a);
    }
    if let Some(g) = &w.gate {
        gate_rules(&mut s, g, a);
    }
    s += "}\n";
    s
}
fn up_rules(s: &mut String, a: &Around) {
    let _ = writeln!(
        s,
        "  chain answers {{
    type filter hook prerouting priority mangle; policy accept;
    iifname \"al*\" ct direction reply ct mark & {MARK} == {MARK} meta mark set meta mark or {MARK}
    iifname {{ \"lo\", \"{UP}\" }} accept
    iifname \"al*\" accept
    ct state new fib daddr type local ct mark set ct mark or {MARK}
  }}
  chain ports {{
    type nat hook prerouting priority -101; policy accept;"
    );
    // Straight to the container, so ports arrive no matter which address of the node they are bound to.
    for v in &a.servers {
        for (p, port) in &v.ports {
            let _ = writeln!(
                s,
                "    iifname \"{UP}\" meta nfproto ipv4 {} dport {port} dnat ip to {}:{port}",
                proto(p),
                v.ip
            );
        }
    }
    let _ = writeln!(
        s,
        "  }}
  chain input {{
    type filter hook input priority -11; policy accept;
    iifname != \"{UP}\" accept
    ct state established,related accept
    icmp type echo-request accept"
    );
    if let Some(p) = a.sftp {
        let _ = writeln!(s, "    tcp dport {p} accept");
    }
    let _ = writeln!(
        s,
        "    drop
  }}
  chain forward {{
    type filter hook forward priority -11; policy accept;
    oifname \"{UP}\" tcp flags & (syn | rst) == syn tcp option maxseg size set rt mtu
    iifname \"{UP}\" ct state established,related accept
    iifname \"{UP}\" ct status dnat accept
    iifname \"{UP}\" drop
    iifname != \"al*\" accept
    oifname {{ \"al*\", \"{UP}\" }} accept
    ct direction reply ct mark & {MARK} == {MARK} accept"
    );
    // Machines with addresses or tunnels of their own have nothing to do with this tunnel.
    if a.machines.is_empty() {
        *s += "    iifname \"alv*\" accept\n";
    } else {
        let _ = writeln!(
            s,
            "    iifname \"alv*\" meta nfproto ipv6 accept\n    iifname \"alv*\" ip saddr != {{ {} }} accept",
            a.machines.join(", ")
        );
    }
    for n in &a.allowed {
        let k = if matches!(n, IpNet::V4(_)) { "ip" } else { "ip6" };
        let _ = writeln!(s, "    {k} daddr {n} accept");
    }
    *s += "    reject with icmpx type admin-prohibited\n  }\n";
}
/// Ports of others that this machine cannot give away, because it needs them itself.
fn refused(g: &TunnelGate, a: &Around) -> Vec<u32> {
    let mut l: Vec<_> = g
        .ports
        .iter()
        .filter(|p| u16::try_from(p.port).is_ok_and(|n| a.busy.contains(&(p.protocol == "udp", n))))
        .map(|p| p.port)
        .collect();
    l.sort_unstable();
    l.dedup();
    l
}
fn gate_rules(s: &mut String, g: &TunnelGate, a: &Around) {
    let Some(IpNet::V4(range)) = net(&g.range) else { return };
    let no = refused(g, a);
    *s += "  chain ports {\n    type nat hook prerouting priority -101; policy accept;\n";
    for p in &g.ports {
        if let Ok(ip) = p.ip.parse::<Ipv4Addr>()
            && range.contains(&ip)
            && (1..=65535).contains(&p.port)
            && (1..=65535).contains(&p.target)
            && !no.contains(&p.port)
        {
            let _ = writeln!(
                s,
                "    meta nfproto ipv4 fib daddr type local {} dport {} dnat ip to {ip}:{}",
                proto(&p.protocol),
                p.port,
                p.target
            );
        }
    }
    // Others get the internet and nothing else: no network of this machine, no other server on it, no programs.
    let _ = writeln!(
        s,
        "  }}
  chain leave {{
    type nat hook postrouting priority srcnat; policy accept;
    ip saddr {range} masquerade
  }}
  chain input {{
    type filter hook input priority -11; policy accept;
    iifname != \"{GATE}\" accept
    ct state established,related accept
    icmp type echo-request accept
    tcp dport {{ 80, 443 }} accept
    drop
  }}
  chain forward {{
    type filter hook forward priority -11; policy accept;
    oifname \"{GATE}\" tcp flags & (syn | rst) == syn tcp option maxseg size set rt mtu
    iifname != \"{GATE}\" oifname != \"{GATE}\" accept
    ct state established,related accept
    ct status dnat accept
    oifname \"{GATE}\" drop
    oifname \"al*\" drop
    ip saddr != {range} drop
    ip daddr {{ {PRIVATE4} }} reject with icmpx type admin-prohibited
  }}"
    );
}

/// Every rule as the arguments of `ip rule add`.
fn routes(w: &SyncTunnel, a: &Around) -> Vec<Vec<String>> {
    let Some(t) = w.up.as_ref().and_then(|u| u.tunnel.as_ref()) else { return vec![] };
    let rule = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
    let mut out =
        vec![rule(&["fwmark", &format!("{MARK}/{MARK}"), "priority", RULE_LOCAL, "lookup", "main"])];
    for from in std::iter::once(&a.subnet).chain(&a.machines) {
        for to in &a.near {
            out.push(rule(&["from", from, "to", to, "priority", RULE_NEAR, "lookup", "main"]));
        }
        out.push(rule(&["from", from, "priority", RULE_TUNNEL, "lookup", TABLE]));
    }
    for i in own(t) {
        out.push(rule(&["from", &i.addr().to_string(), "priority", RULE_TUNNEL, "lookup", TABLE]));
    }
    out
}
/// The tunnel carries IPv4. IPv6 of servers ends at the firewall, so programs use IPv4 at once.
fn own(t: &VmTunnel) -> Vec<IpNet> {
    t.addresses.iter().filter_map(|a| whole(a)).filter(|n| matches!(n, IpNet::V4(_))).collect()
}
async fn clear_routes() {
    for p in [RULE_LOCAL, RULE_NEAR, RULE_TUNNEL] {
        for _ in 0..500 {
            if ip(&["-4", "rule", "del", "priority", p]).await.is_err() {
                break;
            }
        }
    }
}
async fn set_routes(now: &mut Active, want: Vec<Vec<String>>) -> anyhow::Result<()> {
    if now.routes.as_ref() == Some(&want) {
        return Ok(());
    }
    now.routes = None;
    clear_routes().await;
    if !want.is_empty() {
        ip(&["-4", "route", "replace", "unreachable", "default", "metric", "4278198272", "table", TABLE])
            .await?;
    }
    for r in &want {
        let mut a = vec!["-4", "rule", "add"];
        a.extend(r.iter().map(String::as_str));
        ip(&a).await?;
    }
    now.routes = Some(want);
    Ok(())
}
async fn set_rules(now: &mut Active, text: String) -> anyhow::Result<()> {
    if now.rules == text {
        return Ok(());
    }
    exec("nft", &["-f", "-"], Some(text.as_bytes()), 20).await?;
    now.rules = text;
    Ok(())
}
/// Takes over the wanted state. `apply` makes it real.
pub fn accept(app: &App, t: SyncTunnel) -> anyhow::Result<()> {
    anyhow::ensure!(
        t.up.is_none() || t.gate.is_none(),
        "tunnel_chain: a node cannot lend a line that it does not have itself"
    );
    app.store.set("tunnel", &t.encode_to_vec())?;
    *app.tunnel.want.write().unwrap_or_else(|e| e.into_inner()) = t;
    Ok(())
}
pub async fn apply(app: &Arc<App>) -> anyhow::Result<()> {
    let r = make(app).await;
    *app.tunnel.problem.lock().unwrap_or_else(|e| e.into_inner()) =
        r.as_ref().err().map(|e| format!("{e:#}"));
    match &r {
        Ok(()) => app.clear_warning("tunnel"),
        Err(e) => app.warn("tunnel", format!("The tunnel of this node does not work: {e:#}")),
    }
    r
}
async fn make(app: &Arc<App>) -> anyhow::Result<()> {
    let mut now = app.tunnel.lock.lock().await;
    let w = app.tunnel.want();
    app.rt.tunneled.store(w.up.is_some(), std::sync::atomic::Ordering::Relaxed);
    if !app.tunnel.on() {
        if app.store.get("tunnel_set")?.is_some_and(|v| v == b"1") {
            for d in [UP, GATE] {
                let _ = ip(&["link", "del", d]).await;
            }
            clear_routes().await;
            let _ = ip(&["-4", "route", "flush", "table", TABLE]).await;
            exec(
                "nft",
                &["-f", "-"],
                Some(b"table inet airlink_tunnel\ndelete table inet airlink_tunnel\n"),
                20,
            )
            .await?;
            *now = Active::default();
            app.store.set("tunnel_set", b"0")?;
        }
        return Ok(());
    }
    app.store.set("tunnel_set", b"1")?;
    // From here on nothing leaves over the line of this node any more, even if a later step fails.
    let a = around(app);
    // The routes come even without the rules, because they already lead nowhere without the device.
    let rules = set_rules(&mut now, ruleset(&w, &a)).await;
    set_routes(&mut now, routes(&w, &a)).await?;
    rules?;
    for (d, wanted) in [(UP, w.up.is_some()), (GATE, w.gate.is_some())] {
        if !wanted {
            let _ = ip(&["link", "del", d]).await;
        }
    }
    crate::vm::host::wireguard().await?;
    sysctl("ipv4/ip_forward", "1");
    if let Some(e) = pass(&[UP, GATE]).await {
        anyhow::bail!("{e}");
    }
    if let Some(t) = w.gate.as_ref().and_then(|g| g.tunnel.as_ref()) {
        tunnel(GATE, t).await?;
    }
    if let Some(t) = w.up.as_ref().and_then(|u| u.tunnel.as_ref()) {
        anyhow::ensure!(!own(t).is_empty(), "tunnel_needs_address: the tunnel has no IPv4 address");
        let v4 = own(t).iter().map(ToString::to_string).collect();
        tunnel(UP, &VmTunnel { addresses: v4, ..t.clone() }).await?;
        ip(&["-4", "route", "replace", "default", "dev", UP, "table", TABLE]).await?;
    }
    Ok(())
}
/// After changes to servers or machines: their ports and networks, without touching the device.
pub async fn refresh(app: &Arc<App>) {
    if !app.tunnel.on() {
        return;
    }
    let mut now = app.tunnel.lock.lock().await;
    let (w, a) = (app.tunnel.want(), around(app));
    let rules = set_rules(&mut now, ruleset(&w, &a)).await;
    let routes = set_routes(&mut now, routes(&w, &a)).await;
    if let Err(e) = rules.and(routes) {
        app.warn("tunnel", format!("The tunnel of this node does not work: {e:#}"));
    }
}
pub async fn load(app: &Arc<App>) {
    if let Some(w) = app.store.get("tunnel").ok().flatten().and_then(|b| SyncTunnel::decode(&*b).ok()) {
        *app.tunnel.want.write().unwrap_or_else(|e| e.into_inner()) = w;
    }
    let _ = apply(app).await;
    let app = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            if !app.tunnel.on() {
                continue;
            }
            // Other tools sometimes rebuild the firewall of the machine, or remove the device.
            let gone =
                exec("nft", &["list", "chain", "inet", "airlink_tunnel", "forward"], None, 15).await.is_err()
                    || ip(&["-4", "rule", "show", "priority", RULE_TUNNEL])
                        .await
                        .is_ok_and(|t| app.tunnel.want().up.is_some() && t.trim().is_empty());
            if gone {
                *app.tunnel.lock.lock().await = Active::default();
            }
            // The name of the other end is looked up again when nobody answers, because its address may be new.
            let quiet = app.tunnel.want().up.is_some()
                && peers(UP).await.first().and_then(|p| p["seconds"].as_i64()).is_none_or(|s| s > 180);
            if gone || quiet || app.tunnel.problem.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                let _ = apply(&app).await;
            } else {
                let _ = pass(&[UP, GATE]).await;
                refresh(&app).await;
            }
        }
    });
}

async fn peers(d: &str) -> Vec<Value> {
    if !std::path::Path::new("/sys/class/net").join(d).exists() {
        return vec![];
    }
    parse_peers(&exec("wg", &["show", d, "dump"], None, 10).await.unwrap_or_default(), crate::app::now())
}
fn parse_peers(text: &str, now: i64) -> Vec<Value> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<_> = l.split('\t').collect();
            let n = |i: usize| f.get(i)?.parse::<i64>().ok();
            let seen = n(4)?;
            Some(json!({
                "publicKey": f[0],
                "seconds": (seen > 0).then(|| (now - seen).max(0)),
                "rx": n(5)?,
                "tx": n(6)?,
            }))
        })
        .collect()
}
pub async fn state(app: &Arc<App>) -> Value {
    let w = app.tunnel.want();
    json!({
        "problem": app.tunnel.problem.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        "up": peers(UP).await.first(),
        "clients": peers(GATE).await,
        "refused": w.gate.as_ref().map(|g| refused(g, &around(app))).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use airlink_proto::{TunnelPort, TunnelUp};
    fn around() -> Around {
        Around {
            servers: vec![Inside { ip: [10, 213, 0, 2].into(), ports: vec![("tcp".into(), 25565)] }],
            subnet: "10.213.0.0/16".into(),
            machines: vec!["10.99.0.0/22".into()],
            near: vec!["10.213.0.0/16".into(), "10.99.0.0/22".into()],
            allowed: vec![],
            sftp: Some(2022),
            busy: HashSet::from([(false, 443)]),
        }
    }
    fn up() -> SyncTunnel {
        let t =
            VmTunnel { addresses: vec!["198.19.0.2/32".into(), "fd00::2/128".into()], ..Default::default() };
        SyncTunnel { up: Some(TunnelUp { tunnel: Some(t) }), gate: None }
    }
    #[test]
    fn servers_have_no_other_way_out() {
        let s = ruleset(&up(), &around());
        let f = &s[s.find("chain forward").unwrap()..];
        assert!(f.trim_end().ends_with("reject with icmpx type admin-prohibited\n  }\n}"));
        assert!(f.contains("ip saddr != { 10.99.0.0/22 } accept"));
        assert!(s.contains("tcp dport 25565 dnat ip to 10.213.0.2:25565"));
        let r = routes(&up(), &around());
        assert!(r.contains(
            &["from", "10.213.0.0/16", "priority", RULE_TUNNEL, "lookup", TABLE].map(String::from).to_vec()
        ));
        assert!(r.iter().flatten().all(|x| !x.contains("fd00")));
    }
    #[test]
    fn a_gate_keeps_its_own_ports_and_refuses_foreign_addresses() {
        let p = |ip: &str, port| TunnelPort { ip: ip.into(), protocol: "tcp".into(), port, target: port };
        let g = TunnelGate {
            tunnel: None,
            range: "198.19.0.0/16".into(),
            ports: vec![
                p("198.19.0.2", 25565),
                p("198.19.0.2", 443),
                p("10.0.0.1", 25566),
                p("198.19.0.2; accept", 25567),
            ],
        };
        let s = ruleset(&SyncTunnel { up: None, gate: Some(g) }, &around());
        assert_eq!(s.matches(" dnat ip to ").count(), 1);
        assert!(s.contains("tcp dport 25565 dnat ip to 198.19.0.2:25565"));
    }
    #[tokio::test]
    async fn nftables_understands_the_rules() {
        // Only root may ask.
        if !crate::vm::host::found("nft") || exec("nft", &["list", "tables"], None, 10).await.is_err() {
            return;
        }
        let g = TunnelGate {
            tunnel: None,
            range: "198.19.0.0/16".into(),
            ports: vec![TunnelPort { ip: "198.19.0.2".into(), protocol: "udp".into(), port: 9, target: 9 }],
        };
        let mut a = around();
        a.allowed = vec!["192.168.0.0/24".parse().unwrap(), "fd00::/64".parse().unwrap()];
        for w in [up(), SyncTunnel { up: None, gate: Some(g) }] {
            exec("nft", &["-c", "-f", "-"], Some(ruleset(&w, &a).as_bytes()), 10).await.unwrap();
        }
        let vms = crate::vm::net::ruleset(
            &airlink_proto::VmHost {
                only_tunnel: true,
                networks: vec![airlink_proto::VmNetwork {
                    number: 1,
                    nat: true,
                    cidr: "10.98.0.0/24".into(),
                    tunnel: 4,
                }],
                ..Default::default()
            },
            &[],
        );
        exec("nft", &["-c", "-f", "-"], Some(vms.as_bytes()), 10).await.unwrap();
    }
    #[test]
    fn reads_open_ports_and_the_state_of_peers() {
        let t = "  sl  local_address rem_address   st\n 0: 00000000:01BB 00000000:0000 0A\n 1: 0100007F:1F90 0100007F:0001 01\n";
        assert_eq!(parse_listening(t, false), [443]);
        let p = parse_peers("priv\tpub\t51819\toff\nKEY\t(none)\t1.2.3.4:5\t0.0.0.0/0\t100\t7\t8\t25\n", 130);
        assert_eq!(p[0]["seconds"], 30);
        assert!(
            parse_peers("a\tb\t1\toff\nKEY\t(none)\t(none)\t0.0.0.0/0\t0\t0\t0\t25\n", 9)[0]["seconds"]
                .is_null()
        );
    }
}
