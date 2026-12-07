#[macro_use]
extern crate log;
use anyhow::{anyhow, ensure, Context, Result};
use base64::Engine;
use channel::{ChannelDirection, ChannelMessage};
use hdl::{MDnsDiscovery, MDnsServer};
use manager::{Manager, Route, Routes};
use parking_lot::RwLock;
use rand::{distr::Alphanumeric, Rng};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::future::Future;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Instant};
use tokio_util::sync::CancellationToken;
#[cfg(target_os = "linux")]
mod bluetooth;
#[cfg(target_os = "linux")]
mod bluetooth_supervisor;
pub mod channel;
mod crypto;
mod hdl;
mod lan_upgrade;
mod manager;
mod network;
mod outbound;
mod peer_cache;
pub mod qr;
mod session;
mod storage;
pub(crate) mod transport;
mod utils;
pub use hdl::{EndpointInfo, OutboundPayload, State, Visibility};
pub use outbound::OutboundFile;
pub use storage::MAX_TOTAL_BYTES;
pub use manager::SendInfo;
pub use qr::{QrInvitation, QrPeer, QrSendContext, QR_INVITATION_TTL};
pub use utils::DeviceType;
pub use peer_cache::{DISCOVERY_PEER_LIMIT, LAN_PEER_TTL};
pub mod sharing_nearby {
    include!(concat!(env!("OUT_DIR"), "/sharing.nearby.rs"));
}
pub mod securemessage {
    include!(concat!(env!("OUT_DIR"), "/securemessage.rs"));
}
pub mod securegcm {
    include!(concat!(env!("OUT_DIR"), "/securegcm.rs"));
}
pub mod location_nearby_connections {
    include!(concat!(env!("OUT_DIR"), "/location.nearby.connections.rs"));
}

// systemd grants 20s. All engine tasks share this one 15s deadline, leaving
// 5s for process/runtime teardown. Work gets at most 5s after cancellation;
// cleanup ends at 13s, task drain at 14s, and abort/join at the same 15s deadline.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);
const RESTORE_RESERVE: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) struct Shutdown {
    token: CancellationToken,
    deadline: OnceLock<Instant>,
    total: Duration,
    restore: Duration,
    failures: Mutex<Vec<String>>,
}

#[derive(Debug)]
struct ShutdownExpired;

impl std::fmt::Display for ShutdownExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("engine shutdown phase deadline expired; completion was not confirmed")
    }
}

impl std::error::Error for ShutdownExpired {}

#[derive(Debug)]
pub struct StartupCancelled;

impl std::fmt::Display for StartupCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("engine startup canceled")
    }
}

impl std::error::Error for StartupCancelled {}
/// Shared service/engine shutdown owner. Cancel before dropping constructors or
/// tasks: the absolute deadline is recorded before any waiter is woken.
#[derive(Clone, Debug)]
pub struct EngineShutdown(Arc<Shutdown>);

impl Default for EngineShutdown {
    fn default() -> Self {
        Self(Arc::new(Shutdown::new(CancellationToken::new())))
    }
}

impl EngineShutdown {
    pub fn cancel(&self) {
        self.0.cancel();
    }

    pub async fn cancelled(&self) {
        self.0.token.cancelled().await;
    }
}


impl Shutdown {
    fn new(token: CancellationToken) -> Self {
        Self {
            token, deadline: OnceLock::new(), total: SHUTDOWN_TIMEOUT,
            restore: RESTORE_RESERVE, failures: Mutex::new(Vec::new()),
        }
    }

    fn deadline(&self) -> Instant {
        *self.deadline.get_or_init(|| Instant::now() + self.total)
    }

    fn cancel(&self) {
        // Record before waking tasks, so no task can start a fresh grace period.
        self.deadline();
        self.token.cancel();
    }
    fn check_active(&self) -> Result<()> {
        if self.token.is_cancelled() {
            return Err(StartupCancelled.into());
        }
        Ok(())
    }

    fn unconfirmed(&self, error: &anyhow::Error) {
        self.failures.lock().unwrap().push(format!("{error:#}"));
    }
    fn abort_reserve(&self) -> Duration {
        self.total / 15
    }

    fn settings_reserve(&self) -> Duration {
        self.abort_reserve() * 2
    }

    fn radio_reserve(&self) -> Duration {
        self.total * 2 / 5
    }



    async fn finish<T>(
        &self,
        reserve: Duration,
        future: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::pin!(future);
        tokio::select! {
            biased;
            _ = self.token.cancelled() => {
                let deadline = self.deadline() - reserve;
                if Instant::now() >= deadline {
                    return Err(ShutdownExpired.into());
                }
                timeout_at(deadline, future).await.map_err(|_| ShutdownExpired)?
            }
            result = &mut future => result,
        }
    }

    async fn work<T>(&self, future: impl Future<Output = Result<T>>) -> Result<T> {
        self.finish(self.restore, future).await
    }
}

#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub bluetooth: bool,
    pub lan: bool,
    pub hotspot: bool,
}
impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            bluetooth: true,
            lan: true,
            hotspot: true,
        }
    }
}
#[derive(Debug)]
pub struct RQS {
    tracker: Option<JoinSet<()>>,
    shutdown: Option<Arc<Shutdown>>,
    discovery_ctk: Option<CancellationToken>,
    visibility_sender: watch::Sender<Visibility>,
    visibility_receiver: watch::Receiver<Visibility>,
    port_number: Option<u32>,
    pub message_sender: broadcast::Sender<ChannelMessage>,
    options: EngineOptions,
    consent: Arc<AtomicBool>,
    download: Arc<RwLock<PathBuf>>,
    routes: Routes,
    qr_invitation: watch::Sender<Option<Arc<QrInvitation>>>,
    qr_matches: mpsc::Sender<QrPeer>,
    qr_receiver: Option<mpsc::Receiver<QrPeer>>,
    /// The live Bluetooth backend, republished by `bluetooth_supervisor` when the
    /// adapter comes back after a power-off, a BlueZ restart or a late start.
    #[cfg(target_os = "linux")]
    bluetooth: bluetooth_supervisor::Slot<bluetooth::Bluetooth>,
}
impl Default for RQS {
    fn default() -> Self {
        Self::new(Visibility::Invisible, None, None)
    }
}
impl RQS {
    pub fn new(
        visibility: Visibility,
        port_number: Option<u32>,
        download_path: Option<PathBuf>,
    ) -> Self {
        Self::with_options(
            visibility,
            port_number,
            download_path,
            EngineOptions::default(),
        )
    }
    pub fn with_options(
        visibility: Visibility,
        port_number: Option<u32>,
        download_path: Option<PathBuf>,
        options: EngineOptions,
    ) -> Self {
        // Progress is capped at 10Hz per transfer; this bounded queue retains
        // consent/terminal events during normal UI scheduling stalls.
        let (message_sender, _) = broadcast::channel(4096);
        let (visibility_sender, visibility_receiver) = watch::channel(visibility);
        let (qr_invitation, _) = watch::channel(None);
        let (qr_matches, qr_receiver) = mpsc::channel(16);
        Self {
            tracker: None,
            shutdown: None,
            discovery_ctk: None,
            visibility_sender,
            visibility_receiver,
            port_number,
            message_sender,
            options,
            consent: Arc::new(AtomicBool::new(false)),
            download: Arc::new(RwLock::new(
                download_path.unwrap_or_else(utils::get_download_dir),
            )),
            routes: Arc::new(RwLock::new(HashMap::new())),
            qr_invitation,
            qr_matches,
            qr_receiver: Some(qr_receiver),
            #[cfg(target_os = "linux")]
            bluetooth: Arc::new(watch::channel(None).0),
        }
    }
    pub fn set_network_consent(&self, allowed: bool) {
        self.consent.store(allowed, Ordering::Release);
    }
    pub fn set_qr_invitation(&self, invitation: Option<Arc<QrInvitation>>) -> Result<()> {
        if let Some(invitation) = &invitation {
            ensure!(
                self.options.lan
                    && self.shutdown.as_ref().is_some_and(|shutdown| !shutdown.token.is_cancelled()),
                "QR sending requires a running LAN engine"
            );
            ensure!(
                !invitation.is_expired_at(std::time::Instant::now()),
                "QR invitation has expired"
            );
        }
        self.qr_invitation.send_replace(invitation);
        Ok(())
    }
    pub fn take_qr_matches(&mut self) -> Result<mpsc::Receiver<QrPeer>> {
        self.qr_receiver.take().ok_or_else(|| anyhow!("QR match receiver already taken"))
    }
    fn background_error(events: &broadcast::Sender<ChannelMessage>, error: String) {
        let _ = events.send(ChannelMessage {
            direction: ChannelDirection::LibToFront,
            error: Some(error),
            ..Default::default()
        });
    }
    pub async fn run(&mut self, shutdown: EngineShutdown) -> Result<mpsc::Sender<SendInfo>> {
        ensure!(self.tracker.is_none(), "engine is already running");
        ensure!(
            self.options.lan || self.options.bluetooth,
            "no session transport is enabled"
        );
        let shutdown = shutdown.0;
        let token = shutdown.token.clone();
        self.shutdown = Some(shutdown.clone());
        shutdown.check_active()?;
        if let Err(error) = shutdown.work(network::NetworkManager::recover()).await {
            if token.is_cancelled() {
                return Err(error);
            }
            Self::background_error(
                &self.message_sender,
                format!("temporary network recovery: {error:#}"),
            );
        }
        shutdown.check_active()?;
        let endpoint: [u8; 4] = {
            let mut rng = rand::rng();
            std::array::from_fn(|_| rng.sample(Alphanumeric))
        };
        let name = utils::get_hostname()?;
        let listener = if self.options.lan {
            Some(
                TcpListener::bind(("0.0.0.0", u16::try_from(self.port_number.unwrap_or(0))?))
                    .await?,
            )
        } else {
            None
        };
        let mdns = match &listener {
            Some(listener) => Some(MDnsServer::new(
                endpoint,
                listener.local_addr()?.port(),
                self.visibility_receiver.clone(),
                &name,
            )?),
            None => None,
        };
        let mut tracker = JoinSet::new();
        let (incoming_sender, incoming_receiver) = mpsc::channel(16);
        #[cfg(target_os = "linux")]
        if self.options.bluetooth {
            let first = bluetooth::Bluetooth::new(
                endpoint,
                name.clone(),
                self.visibility_receiver.clone(),
                self.message_sender.clone(),
                shutdown.clone(),
            )
            .await;
            if token.is_cancelled() {
                match first {
                    Err(error) => return Err(error),
                    Ok(_) => return Err(StartupCancelled.into()),
                }
            }
            let start = match first {
                Ok(bluetooth) => bluetooth_supervisor::Start::Running(bluetooth),
                Err(error) => {
                    let message = format!("Bluetooth initialization: {error:#}");
                    Self::background_error(&self.message_sender, message.clone());
                    if !self.options.lan {
                        return Err(error);
                    }
                    bluetooth_supervisor::Start::Failed(message)
                }
            };
            // LAN does not depend on Bluetooth, but Bluetooth must come back by itself
            // after the adapter is powered off, BlueZ restarts or the adapter was not
            // ready at startup. The supervisor rebuilds it through `Bluetooth::new`.
            let (make_name, make_visibility, make_events) = (
                name.clone(),
                self.visibility_receiver.clone(),
                self.message_sender.clone(),
            );
            let (run_token, events) = (token.clone(), self.message_sender.clone());
            tracker.spawn(bluetooth_supervisor::supervise(
                self.bluetooth.clone(),
                start,
                move |shutdown| {
                    bluetooth::Bluetooth::new(
                        endpoint,
                        make_name.clone(),
                        make_visibility.clone(),
                        make_events.clone(),
                        shutdown,
                    )
                },
                move |bluetooth| bluetooth.run(incoming_sender.clone(), run_token.clone()),
                move |message| Self::background_error(&events, message),
                bluetooth_supervisor::Pace::DEFAULT,
                shutdown.clone(),
            ));
        }
        #[cfg(not(target_os = "linux"))]
        if self.options.bluetooth {
            Self::background_error(
                &self.message_sender,
                "Bluetooth backend requires Linux BlueZ".into(),
            );
            if !self.options.lan {
                return Err(anyhow!("Bluetooth unavailable"));
            }
        }
        if let Some(mut mdns) = mdns {
            let child = token.clone();
            let events = self.message_sender.clone();
            tracker.spawn(async move {
                if let Err(error) = mdns.run(child).await {
                    Self::background_error(&events, format!("LAN advertisement: {error:#}"));
                }
            });
        }
        let (send_sender, send_receiver) = mpsc::channel(16);
        let lan_upgrade_host = match &listener {
            Some(listener) => Some(lan_upgrade::LanUpgradeHost::new(
                listener.local_addr()?.port(),
            )),
            None => None,
        };
        let manager = Manager {
            endpoint,
            name,
            events: self.message_sender.clone(),
            visibility: self.visibility_receiver.clone(),
            download: self.download.clone(),
            consent: self.consent.clone(),
            lan: self.options.lan,
            hotspot: self.options.hotspot,
            routes: self.routes.clone(),
            lan_upgrade_host,
            #[cfg(target_os = "linux")]
            bluetooth: self.bluetooth.subscribe(),
        };
        let child = token.clone();
        let events = self.message_sender.clone();
        tracker.spawn(async move {
            if let Err(error) = manager
                .run(listener, incoming_receiver, send_receiver, child)
                .await
            {
                Self::background_error(&events, format!("session manager: {error:#}"));
            }
        });
        self.tracker = Some(tracker);
        self.shutdown = Some(shutdown);
        Ok(send_sender)
    }
    pub fn discovery(&mut self, sender: broadcast::Sender<EndpointInfo>) -> Result<()> {
        self.stop_discovery();
        let tracker = self
            .tracker
            .as_mut()
            .ok_or_else(|| anyhow!("engine must start before discovery"))?;
        let token = self.shutdown.as_ref().context("engine shutdown owner missing")?.token.child_token();
        let (proxy, _) = broadcast::channel(256);
        let mut receive = proxy.subscribe();
        let mdns = if self.options.lan {
            Some(MDnsDiscovery::new(
                proxy.clone(), self.qr_invitation.subscribe(), self.qr_matches.clone(),
            )?)
        } else {
            None
        };
        self.discovery_ctk = Some(token.clone());
        if let Some(mdns) = mdns {
            let child = token.clone();
            let events = self.message_sender.clone();
            tracker.spawn(async move {
                if let Err(error) = mdns.run(child).await {
                    Self::background_error(&events, format!("LAN discovery: {error:#}"));
                }
            });
        }
        #[cfg(target_os = "linux")]
        if self.options.bluetooth {
            // Follows the published backend, so discovery restarts on a rebuilt instance.
            let events = self.message_sender.clone();
            let shutdown = self.shutdown.as_ref().context("engine shutdown owner missing")?.clone();
            tracker.spawn(bluetooth_supervisor::follow(
                self.bluetooth.subscribe(),
                move |bluetooth, ctk| bluetooth.discover(proxy.clone(), ctk, shutdown.clone()),
                move |message| Self::background_error(&events, message),
                token.clone(),
            ));
        }
        let child = token.clone();
        let routes = self.routes.clone();
        let events = self.message_sender.clone();
        tracker.spawn(async move {
            let mut cache = peer_cache::PeerCache::default();
            let mut endpoints: HashMap<String, (String, String)> = HashMap::new();
            let mut expiry = tokio::time::interval(std::time::Duration::from_secs(1));
            expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = child.cancelled() => break,
                    _ = expiry.tick() => {
                        let mut map = routes.write();
                        let mut changed = false;
                        cache.expire(std::time::Instant::now(), |peer| {
                            changed |= update_discovery_index(&mut endpoints, &peer);
                            let _ = sender.send(peer);
                        });
                        if changed {
                            rebuild_discovery_routes(&cache, &endpoints, &mut map);
                        }
                    }
                    message = receive.recv() => {
                        let mut map = routes.write();
                        let mut changed = false;
                        match message {
                            Ok(peer) => cache.apply(peer, std::time::Instant::now(), |peer| {
                                changed |= update_discovery_index(&mut endpoints, &peer);
                                let _ = sender.send(peer);
                            }),
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                cache.clear(|peer| {
                                    changed |= update_discovery_index(&mut endpoints, &peer);
                                    let _ = sender.send(peer);
                                });
                                Self::background_error(&events, "discovery channel lagged; cached peers withdrawn".into());
                            }
                            Err(broadcast::error::RecvError::Closed) => {
                                cache.clear(|peer| {
                                    changed |= update_discovery_index(&mut endpoints, &peer);
                                    let _ = sender.send(peer);
                                });
                                map.clear();
                                break;
                            }
                        }
                        if changed {
                            rebuild_discovery_routes(&cache, &endpoints, &mut map);
                        }
                    }
                }
            }
        });
        Ok(())
    }
    pub fn stop_discovery(&mut self) {
        if let Some(token) = self.discovery_ctk.take() {
            token.cancel();
        }
        self.routes.write().clear();
    }
    pub fn change_visibility(&mut self, visibility: Visibility) {
        self.visibility_sender.send_replace(visibility);
    }
    pub async fn stop(&mut self) -> Result<()> {
        if let Some(shutdown) = &self.shutdown {
            shutdown.cancel();
        }
        self.stop_discovery();
        self.qr_invitation.send_replace(None);
        #[cfg(target_os = "linux")]
        self.bluetooth.send_replace(None);
        if let Some(mut tracker) = self.tracker.take() {
            let shutdown = self.shutdown.as_ref().context("engine shutdown owner missing")?;
            let drain = async {
                let mut errors = Vec::new();
                while let Some(result) = tracker.join_next().await {
                    if let Err(error) = result {
                        errors.push(error.to_string());
                    }
                }
                ensure!(errors.is_empty(), "engine tasks failed: {}", errors.join("; "));
                Ok(())
            };
            if let Err(error) = shutdown.finish(shutdown.abort_reserve(), drain).await {
                tracker.abort_all();
                let abort = async {
                    while tracker.join_next().await.is_some() {}
                    Ok(())
                };
                let aborted = shutdown.finish(Duration::ZERO, abort).await;
                // Never claim success for an unconfirmed restore or detached
                // task; durable recovery intent survives bounded abort/join.
                return Err(error.context(format!(
                    "engine task drain failed; abort result: {aborted:?}; pending recovery journals retained"
                )));
            }
        }
        if let Some(shutdown) = &self.shutdown {
            let failures = shutdown.failures.lock().unwrap();
            ensure!(failures.is_empty(),
                "engine shutdown restoration was not confirmed: {}", failures.join("; "));
        }
        self.shutdown = None;
        Ok(())
    }
    pub fn set_download_path(&self, path: Option<PathBuf>) {
        *self.download.write() = path.unwrap_or_else(utils::get_download_dir);
    }
}
fn update_discovery_index(
    endpoints: &mut HashMap<String, (String, String)>,
    peer: &EndpointInfo,
) -> bool {
    if peer.present != Some(true) {
        return endpoints.remove(&peer.id).is_some();
    }
    let Some(endpoint) = discovery_endpoint(peer) else {
        return endpoints.remove(&peer.id).is_some();
    };
    let transport = peer.transport.clone().unwrap_or_else(|| {
        if peer.id.starts_with("bt:") { "bluetooth" } else { "lan" }.into()
    });
    if endpoints
        .get(&peer.id)
        .is_some_and(|previous| previous.0 == endpoint && previous.1 == transport)
    {
        return false;
    }
    endpoints.insert(peer.id.clone(), (endpoint, transport));
    true
}

fn rebuild_discovery_routes(
    cache: &peer_cache::PeerCache,
    endpoints: &HashMap<String, (String, String)>,
    routes: &mut HashMap<String, Route>,
) {
    routes.clear();
    for peer in cache.peers() {
        let address = &peer.id;
        let Some((endpoint, transport)) = endpoints.get(address) else { continue; };
        let preferred = if transport == "bluetooth" {
            endpoints
                .iter()
                .find(|(_, peer)| peer.0 == *endpoint && peer.1 == "lan")
                .map(|(address, _)| address.clone())
        } else {
            None
        };
        let fallback = if transport == "lan" {
            endpoints
                .iter()
                .find(|(_, peer)| peer.0 == *endpoint && peer.1 == "bluetooth")
                .map(|(address, _)| address.clone())
        } else {
            None
        };
        routes.insert(address.clone(), Route { endpoint: endpoint.clone(), preferred, fallback });
    }
}

fn discovery_endpoint(peer: &EndpointInfo) -> Option<String> {
    if let Some(endpoint) = peer.fullname.strip_prefix("endpoint:") {
        return (endpoint.len() == 4).then(|| endpoint.to_owned());
    }
    if peer.transport.as_deref() != Some("lan") {
        return None;
    }
    let record = peer.fullname.split('.').next()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(record)
        .ok()?;
    if bytes.len() < 8 || bytes[0] & 0x1f != 3 || bytes[5..8] != [0xfc, 0x9f, 0x5e] {
        return None;
    }
    String::from_utf8(bytes[1..5].to_vec()).ok()
}

#[cfg(test)]
mod discovery_route_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn qr_context_requires_running_lan_but_cleanup_and_receiver_take_are_independent() {
        let mut engine = RQS::default();
        let invitation = Arc::new(QrInvitation::new().unwrap());
        engine.set_qr_invitation(None).unwrap();
        assert!(engine.set_qr_invitation(Some(invitation.clone())).is_err());
        let _receive = engine.take_qr_matches().unwrap();
        assert!(engine.take_qr_matches().is_err());
        let shutdown = EngineShutdown::default();
        engine.shutdown = Some(shutdown.0.clone());
        engine.set_qr_invitation(Some(invitation.clone())).unwrap();
        assert_eq!(engine.qr_invitation.borrow().as_ref().unwrap().id(), invitation.id());
        engine.set_qr_invitation(None).unwrap();
        assert!(engine.qr_invitation.borrow().is_none());
        engine.options.lan = false;
        assert!(engine.set_qr_invitation(Some(invitation.clone())).is_err());
        engine.options.lan = true;
        shutdown.cancel();
        assert!(engine.set_qr_invitation(Some(invitation)).is_err());
        engine.set_qr_invitation(None).unwrap();
    }

    fn lan(endpoint: &str, address: &str) -> EndpointInfo {
        let mut record = [3, 0, 0, 0, 0, 0xfc, 0x9f, 0x5e];
        record[1..5].copy_from_slice(endpoint.as_bytes());
        EndpointInfo {
            fullname: format!("{}._FC9F5ED42C8A._tcp.local.", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(record)),
            id: address.into(),
            present: Some(true),
            transport: Some("lan".into()),
            ..Default::default()
        }
    }

    #[test]
    fn lan_replacement_and_expiry_remove_stale_preference_and_fallback_routes() {
        let at = Instant::now();
        let mut cache = peer_cache::PeerCache::default();
        let mut index = HashMap::new();
        let mut routes = HashMap::new();
        let bluetooth = EndpointInfo {
            fullname: "endpoint:PEER".into(), id: "bt:phone".into(),
            present: Some(true), transport: Some("bluetooth".into()),
            ..Default::default()
        };
        for peer in [bluetooth, lan("PEER", "192.0.2.1:1234"), lan("PEER", "192.0.2.2:5678")] {
            cache.apply(peer, at, |peer| { update_discovery_index(&mut index, &peer); });
            rebuild_discovery_routes(&cache, &index, &mut routes);
        }
        assert!(!routes.contains_key("192.0.2.1:1234"));
        assert_eq!(routes["bt:phone"].preferred.as_deref(), Some("192.0.2.2:5678"));
        assert_eq!(routes["192.0.2.2:5678"].fallback.as_deref(), Some("bt:phone"));
        cache.expire(at + LAN_PEER_TTL, |peer| { update_discovery_index(&mut index, &peer); });
        rebuild_discovery_routes(&cache, &index, &mut routes);
        assert_eq!(routes.len(), 1);
        assert!(routes["bt:phone"].preferred.is_none());
        assert!(!index.contains_key("192.0.2.2:5678"));
    }

    #[test]
    fn source_budget_and_lag_reset_bound_all_routing_indices() {
        let at = Instant::now();
        let mut cache = peer_cache::PeerCache::default();
        let mut index = HashMap::new();
        let mut routes = HashMap::new();
        for number in 0..(DISCOVERY_PEER_LIMIT * 3) {
            cache.apply(lan(&format!("{number:04x}"), &format!("192.0.2.1:{}", 10000 + number)), at,
                |peer| { update_discovery_index(&mut index, &peer); });
            rebuild_discovery_routes(&cache, &index, &mut routes);
            assert!(index.len() <= DISCOVERY_PEER_LIMIT && routes.len() <= DISCOVERY_PEER_LIMIT);
        }
        assert_eq!(routes.len(), DISCOVERY_PEER_LIMIT);
        cache.clear(|peer| { update_discovery_index(&mut index, &peer); });
        rebuild_discovery_routes(&cache, &index, &mut routes);
        assert!(index.is_empty() && routes.is_empty());
    }
}

