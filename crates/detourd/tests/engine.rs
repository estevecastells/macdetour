//! Drive the detour state machine against a fake platform.

use detour_core::plan::Probe;
use detour_core::protocol::Phase;
use detour_core::{Cidr, Config};
use detourd::engine::{Engine, Network, Platform, TunGuard, TunnelCtl};
use detourd::system::DefaultRoute;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct World {
    routes: BTreeSet<Cidr>,
    deleted: Vec<Cidr>,
    tuns_created: usize,
    tun_alive: Option<Arc<AtomicBool>>,
    fail_start_tun: bool,
    tunnel_up: bool,
    tunnel_restarts: usize,
    tunnel_stopped: usize,
    list: Result<String, String>,
    probes: HashMap<Cidr, Probe>,
    probe_gates: VecDeque<tokio::sync::oneshot::Receiver<()>>,
    probe_started: Option<tokio::sync::mpsc::UnboundedSender<Option<String>>>,
    direct_network: bool,
    network: Network,
    fail_route: Option<Cidr>,
    fetched_via_socks: Vec<Option<u16>>,
    network_reads: usize,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn new() -> Self {
        let w = World {
            list: Ok("188.114.96.5\n188.114.97.5\n104.21.0.1\n93.184.216.34\n".into()),
            direct_network: true,
            network: Network {
                ipv4: DefaultRoute { interface: Some("en0".into()), gateway: Some("192.168.1.1".into()) },
                ipv6: DefaultRoute::default(),
            },
            routes: BTreeSet::new(),
            deleted: Vec::new(),
            tuns_created: 0,
            tun_alive: None,
            fail_start_tun: false,
            tunnel_up: false,
            tunnel_restarts: 0,
            tunnel_stopped: 0,
            probes: HashMap::new(),
            probe_gates: VecDeque::new(),
            probe_started: None,
            fail_route: None,
            fetched_via_socks: Vec::new(),
            network_reads: 0,
        };
        let fake = Fake(Arc::new(Mutex::new(w)));
        fake.set_probe("188.114.96.5", Probe::Blocked);
        fake.set_probe("188.114.97.5", Probe::Blocked);
        fake.set_probe("104.21.0.1", Probe::Reachable);
        fake.set_probe("93.184.216.34", Probe::Blocked);
        fake
    }

    fn w(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }

    fn set_probe(&self, ip: &str, probe: Probe) {
        self.w().probes.insert(ip.parse().unwrap(), probe);
    }

    fn routes(&self) -> Vec<String> {
        self.w().routes.iter().map(|c| c.to_string()).collect()
    }
}

struct FakeTun(Arc<AtomicBool>);

impl TunGuard for FakeTun {
    fn name(&self) -> &str {
        "utun9"
    }
    fn alive(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    fn index(&self) -> Option<u16> {
        Some(9)
    }
}

struct FakeTunnel(Fake);

impl TunnelCtl for FakeTunnel {
    fn poll(&mut self) -> impl Future<Output = bool> + Send {
        let up = self.0.w().tunnel_up;
        async move { up }
    }
    fn restart_now(&mut self) -> impl Future<Output = ()> + Send {
        self.0.w().tunnel_restarts += 1;
        async {}
    }
    fn stop(&mut self) -> impl Future<Output = ()> + Send {
        self.0.w().tunnel_stopped += 1;
        async {}
    }
    fn reconnects(&self) -> u32 {
        0
    }
    fn connected_since(&self) -> Option<u64> {
        self.0.w().tunnel_up.then_some(1)
    }
    fn last_error(&self) -> Option<String> {
        None
    }
}

impl Platform for Fake {
    type Tun = FakeTun;
    type Tunnel = FakeTunnel;

    fn start_tun(&self, _cfg: &Config) -> Result<FakeTun, String> {
        let mut w = self.w();
        if w.fail_start_tun {
            return Err("utun unavailable".into());
        }
        let alive = Arc::new(AtomicBool::new(true));
        w.tuns_created += 1;
        w.tun_alive = Some(alive.clone());
        Ok(FakeTun(alive))
    }
    fn tunnel(&self, _cfg: &Config) -> FakeTunnel {
        FakeTunnel(self.clone())
    }
    fn add_route(&self, dest: &Cidr, interface: &str) -> Result<(), String> {
        assert_eq!(interface, "utun9");
        let mut w = self.w();
        if w.fail_route == Some(*dest) {
            return Err("boom".into());
        }
        w.routes.insert(*dest);
        Ok(())
    }
    fn delete_route(&self, dest: &Cidr, _interface: &str) -> Result<(), String> {
        let mut w = self.w();
        w.routes.remove(dest);
        w.deleted.push(*dest);
        Ok(())
    }
    fn network(&self) -> Network {
        let mut w = self.w();
        w.network_reads += 1;
        w.network.clone()
    }
    fn fetch_list(&self, _url: String, socks: Option<u16>) -> impl Future<Output = Result<String, String>> + Send {
        let mut w = self.w();
        w.fetched_via_socks.push(socks);
        let list = w.list.clone();
        async move { list }
    }
    fn probe(
        &self,
        entries: Vec<Cidr>,
        network: Network,
        control: Option<SocketAddr>,
        _timeout: Duration,
    ) -> impl Future<Output = Option<Vec<(Cidr, Option<Probe>)>>> + Send {
        let mut w = self.w();
        assert_eq!(control, Some("93.184.216.34:22".parse().unwrap()), "control probe targets the tunnel server");
        let gate = w.probe_gates.pop_front();
        if let Some(tx) = &w.probe_started {
            let _ = tx.send(network.ipv4.interface.clone());
        }
        let out = w
            .direct_network
            .then(|| entries.into_iter().map(|c| (c, Some(*w.probes.get(&c).unwrap_or(&Probe::Reachable)))).collect());
        async move {
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            out
        }
    }
    fn now_unix(&self) -> u64 {
        1_760_112_000
    }
}

fn config() -> Config {
    Config { ssh_host: "93.184.216.34".into(), ssh_user: "tunnel".into(), ..Config::default() }
}

#[tokio::test(start_paused = true)]
async fn detours_only_blocked_destinations_and_never_the_server() {
    let fake = Fake::new();
    let (engine, handle, rx) = Engine::new(config(), fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));

    let status = handle.set_enabled(true).await.unwrap();
    assert!(status.enabled);
    tokio::time::sleep(Duration::from_secs(5)).await;

    assert_eq!(fake.routes(), vec!["188.114.96.5", "188.114.97.5"], "reachable and server addresses stay direct");
    let status = handle.status();
    assert_eq!(status.routes.interface.as_deref(), Some("utun9"));
    assert_eq!(status.routes.ipv4, 2);
    assert_eq!(status.list.listed, 4);
    assert_eq!(status.list.reachable, 1);
    assert_eq!(status.phase, Phase::Connecting, "tunnel not up yet");

    fake.w().tunnel_up = true;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(handle.status().phase, Phase::Active);

    handle.set_enabled(false).await.unwrap();
    assert!(fake.routes().is_empty(), "switching off removes every route");
    assert_eq!(fake.w().tunnel_stopped, 1);
    assert_eq!(handle.status().phase, Phase::Off);
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn refreshes_add_new_blocks_without_removing_old_routes() {
    let fake = Fake::new();
    let mut cfg = config();
    cfg.refresh_secs = 60;
    let (engine, handle, rx) = Engine::new(cfg, fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));
    handle.set_enabled(true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(fake.routes(), vec!["188.114.96.5", "188.114.97.5"]);

    // The block moves: one address is unblocked and drops off the list, a new one appears.
    fake.w().list = Ok("188.114.97.5\n104.18.0.1\n".into());
    fake.set_probe("104.18.0.1", Probe::Blocked);
    fake.set_probe("188.114.96.5", Probe::Reachable);
    tokio::time::sleep(Duration::from_secs(65)).await;

    assert_eq!(
        fake.routes(),
        vec!["104.18.0.1", "188.114.96.5", "188.114.97.5"],
        "routes are sticky while on: removing one would cut live connections"
    );
    assert!(fake.w().deleted.is_empty());
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn no_direct_network_means_no_new_routes() {
    let fake = Fake::new();
    fake.w().direct_network = false;
    let (engine, handle, rx) = Engine::new(config(), fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));
    handle.set_enabled(true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(fake.routes().is_empty(), "an offline probe must not mark everything blocked");
    assert!(handle.status().last_error.unwrap().contains("no direct connection"));
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_downloads_keep_existing_routes_and_retry() {
    let fake = Fake::new();
    let mut cfg = config();
    cfg.extra_routes = vec!["188.114.96.0/20".parse().unwrap()];
    let (engine, handle, rx) = Engine::new(cfg, fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));
    fake.w().list = Err("HTTP 503".into());
    handle.set_enabled(true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(fake.routes(), vec!["188.114.96.0/20"], "extra routes go in immediately");
    assert!(handle.status().last_error.unwrap().contains("HTTP 503"));

    fake.w().list = Ok("104.18.0.1\n".into());
    fake.set_probe("104.18.0.1", Probe::Blocked);
    tokio::time::sleep(Duration::from_secs(65)).await;
    assert_eq!(fake.routes(), vec!["104.18.0.1", "188.114.96.0/20"], "retried after a minute");
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn network_change_restarts_the_tunnel_and_reprobes() {
    let fake = Fake::new();
    let (engine, handle, rx) = Engine::new(config(), fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));
    handle.set_enabled(true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let fetches = fake.w().fetched_via_socks.len();

    fake.w().network.ipv4 = DefaultRoute { interface: Some("en1".into()), gateway: Some("192.168.1.1".into()) };
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(fake.w().tunnel_restarts, 1, "a new network gets a fresh ssh session at once");
    assert!(fake.w().fetched_via_socks.len() > fetches, "and a fresh probe");
    assert_eq!(handle.status().primary_interface.as_deref(), Some("en1"));
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_dead_interface_is_recreated_with_its_routes() {
    let fake = Fake::new();
    let (engine, handle, rx) = Engine::new(config(), fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));
    handle.set_enabled(true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let alive = fake.w().tun_alive.clone().unwrap();
    alive.store(false, Ordering::SeqCst);
    // Interface death takes its routes with it.
    fake.w().routes.clear();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(fake.w().tuns_created, 2);
    assert_eq!(fake.routes(), vec!["188.114.96.5", "188.114.97.5"]);
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn persisted_state_restores_the_detour_and_shutdown_keeps_it() {
    let dir = std::env::temp_dir().join(format!("macdetour-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = dir.join("state.json");
    std::fs::write(&state, r#"{"enabled":true}"#).unwrap();

    let fake = Fake::new();
    let (engine, handle, rx) = Engine::new(config(), fake.clone(), Some(state.clone())).handle_pair();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(engine.run(rx, async move {
        let _ = stop_rx.await;
    }));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(handle.status().enabled, "restored at startup");
    assert_eq!(fake.routes().len(), 2);

    stop_tx.send(()).unwrap();
    task.await.unwrap();
    assert!(fake.routes().is_empty(), "shutdown cleans up routes");
    assert_eq!(std::fs::read_to_string(&state).unwrap(), r#"{"enabled":true}"#, "but remembers it was on");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn refresh_requires_the_detour_to_be_on() {
    let fake = Fake::new();
    let (engine, handle, rx) = Engine::new(config(), fake, None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));
    assert!(handle.refresh().await.unwrap_err().contains("off"));
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_failed_route_is_reported_and_others_still_install() {
    let fake = Fake::new();
    fake.w().fail_route = Some("188.114.96.5".parse().unwrap());
    let (engine, handle, rx) = Engine::new(config(), fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));
    handle.set_enabled(true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(fake.routes(), vec!["188.114.97.5"]);
    assert!(handle.status().last_error.unwrap().contains("188.114.96.5"));
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn routing_events_drive_network_checks_instead_of_polling() {
    let fake = Fake::new();
    let (events_tx, events_rx) = tokio::sync::mpsc::channel(8);
    let engine = Engine::new(config(), fake.clone(), None).with_network_events(events_rx);
    let (engine, handle, rx) = engine.handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));
    handle.set_enabled(true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let reads = fake.w().network_reads;

    // Quiet network: no reads between fallback checks.
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(fake.w().network_reads, reads, "no polling without events");

    // Events about our own detour routes (utun index 9) are ignored.
    for _ in 0..50 {
        events_tx.send(9).await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(fake.w().network_reads, reads, "own routes never trigger a check");

    // A burst of foreign events is debounced into one check that sees the change.
    fake.w().network.ipv4 = DefaultRoute { interface: Some("en1".into()), gateway: Some("10.0.0.1".into()) };
    for _ in 0..5 {
        events_tx.send(4).await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(fake.w().network_reads, reads + 1, "one debounced read");
    assert_eq!(fake.w().tunnel_restarts, 1);
    assert_eq!(handle.status().primary_interface.as_deref(), Some("en1"));

    // A missed event is still caught by the fallback check.
    fake.w().network.ipv4 = DefaultRoute { interface: Some("en0".into()), gateway: Some("192.168.1.1".into()) };
    tokio::time::sleep(Duration::from_secs(62)).await;
    assert_eq!(handle.status().primary_interface.as_deref(), Some("en0"));
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn enable_filters_extra_routes_against_server_never_reserved_and_limit() {
    let fake = Fake::new();
    fake.w().list = Ok(String::new());
    let mut cfg = config();
    cfg.never_routes = vec!["104.21.0.0/16".parse().unwrap()];
    cfg.extra_routes = vec![
        "93.184.216.0/24".parse().unwrap(), // overlaps ssh_host 93.184.216.34
        "104.21.5.5".parse().unwrap(),      // covered by never_routes
        "192.0.0.0/8".parse().unwrap(),     // overlaps 192.168.0.0/16
        "188.114.96.0/20".parse().unwrap(), // valid #1
        "104.18.0.0/20".parse().unwrap(),   // valid #2 (exceeds max_routes = 1)
    ];
    cfg.max_routes = 1;
    let (engine, handle, rx) = Engine::new(cfg, fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));

    handle.set_enabled(true).await.unwrap();
    assert_eq!(fake.routes(), vec!["188.114.96.0/20"]);

    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn network_change_mid_refresh_reprobes_new_network_and_ignores_stale_result() {
    let fake = Fake::new();
    fake.w().list = Ok("188.114.96.5\n104.18.0.1\n".into());
    fake.set_probe("188.114.96.5", Probe::Blocked);
    fake.set_probe("104.18.0.1", Probe::Reachable);

    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    fake.w().probe_gates.push_back(gate_rx);
    fake.w().probe_started = Some(started_tx);

    let (engine, handle, rx) = Engine::new(config(), fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));

    handle.set_enabled(true).await.unwrap();
    assert_eq!(started_rx.recv().await, Some(Some("en0".into())));

    // Switch networks while the en0 probe is still in flight.
    fake.w().network.ipv4 = DefaultRoute { interface: Some("en1".into()), gateway: Some("10.0.0.1".into()) };
    fake.set_probe("188.114.96.5", Probe::Reachable);
    fake.set_probe("104.18.0.1", Probe::Blocked);
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Release the old probe in case it was not aborted.
    let _ = gate_tx.send(());
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert_eq!(started_rx.try_recv().ok(), Some(Some("en1".into())), "must immediately re-probe on the new network");
    assert_eq!(fake.routes(), vec!["104.18.0.1"], "stale en0 probe results must not be installed on en1");
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn disable_and_reenable_mid_refresh_ignores_stale_result() {
    let fake = Fake::new();
    fake.w().list = Ok("188.114.96.5\n".into());
    fake.set_probe("188.114.96.5", Probe::Blocked);

    let (gate1_tx, gate1_rx) = tokio::sync::oneshot::channel();
    let (gate2_tx, gate2_rx) = tokio::sync::oneshot::channel();
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    fake.w().probe_gates.push_back(gate1_rx);
    fake.w().probe_gates.push_back(gate2_rx);
    fake.w().probe_started = Some(started_tx);

    let (engine, handle, rx) = Engine::new(config(), fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));

    handle.set_enabled(true).await.unwrap();
    assert_eq!(started_rx.recv().await, Some(Some("en0".into())));

    // Toggle off and back on while session #1's refresh is still in flight.
    handle.set_enabled(false).await.unwrap();
    fake.w().list = Ok("104.18.0.1\n".into());
    fake.set_probe("104.18.0.1", Probe::Blocked);
    handle.set_enabled(true).await.unwrap();
    assert_eq!(started_rx.recv().await, Some(Some("en0".into())));

    // Completing session #1's refresh must not install stale routes or clear session #2's refreshing flag.
    let _ = gate1_tx.send(());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fake.routes().is_empty(), "stale session #1 routes must not leak into session #2");
    assert!(handle.status().list.refreshing, "session #2 refresh is still running");

    // Completing session #2's refresh installs only session #2's routes.
    let _ = gate2_tx.send(());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fake.routes(), vec!["104.18.0.1"]);
    assert!(!handle.status().list.refreshing);
    drop(handle);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn dead_interface_recreate_failure_publishes_off_and_error() {
    let fake = Fake::new();
    let (engine, handle, rx) = Engine::new(config(), fake.clone(), None).handle_pair();
    let task = tokio::spawn(engine.run(rx, std::future::pending()));

    handle.set_enabled(true).await.unwrap();
    fake.w().tunnel_up = true;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(handle.status().phase, Phase::Active);

    fake.w().fail_start_tun = true;
    fake.w().tun_alive.clone().unwrap().store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(5)).await;

    let status = handle.status();
    assert!(!status.enabled, "failed interface recreation must publish disabled status");
    assert_eq!(status.phase, Phase::Off);
    assert!(status.last_error.as_deref().is_some_and(|e| e.contains("cannot create the tunnel interface")));
    drop(handle);
    task.await.unwrap();
}
