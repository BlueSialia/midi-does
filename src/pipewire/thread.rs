use pipewire as pw;
use pipewire::device::{Device, DeviceListener};
use pipewire::link::{Link, LinkListener};
use pipewire::node::{Node, NodeListener};
use pipewire::spa::param::ParamType;
use pipewire::spa::pod::Pod;
use pipewire::spa::utils::Direction;
use pipewire::types::ObjectType;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::objects::{PwCommand, PwEvent, PwObject, PwObjectType};
use super::spa::{
    PropUpdate, RouteInfo, build_props_pod, build_route_pod, parse_props_volume, parse_route,
};

/// Window over which snapshot-affecting changes are coalesced into one event.
const SNAPSHOT_COALESCE_INTERVAL: Duration = Duration::from_millis(5);
/// How often to re-request device routes that never arrived.
const ROUTE_RECONCILE_INTERVAL: Duration = Duration::from_secs(2);
/// How long to wait for the core handshake (`info`/`done`) before deciding
/// the PipeWire connection is not live and retrying. Independent of how
/// many audio objects exist.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Internal messages carried over the native PipeWire loop channel.
///
/// The public `PwCommand`/`PwEvent` contracts stay unchanged; this wrapper
/// adds coalesced snapshot and loop-control signals.
enum BridgeMsg {
    Command(PwCommand),
    SnapshotDirty,
    Disconnected,
}

/// Shared state, accessed only from the PipeWire main loop thread. All
/// listeners and timers run on that thread, so `Rc<RefCell>` is sufficient.
#[derive(Default)]
struct State {
    objects: Vec<PwObject>,
    /// Bound node proxies plus their listeners, keyed by node id. The proxy is
    /// used for native volume/mute writes; the listener keeps the subscription alive.
    nodes: HashMap<u32, (Node, NodeListener)>,
    /// Bound device proxies plus their listeners, keyed by device id.
    devices: HashMap<u32, (Rc<Device>, DeviceListener)>,
    /// Device id -> its routes, populated from `Route` param events.
    routes: HashMap<u32, Vec<RouteInfo>>,
    /// Node id -> device id, from registry props; drives `Route` subscription.
    node_device: HashMap<u32, u32>,
    /// Node id -> (device id, ACP profile device index) for hardware endpoints.
    node_routes: HashMap<u32, (u32, u32)>,
    /// Rate limiter for route-mirror warnings.
    last_route_warn: Cell<Option<Instant>>,
    /// Port id -> (owning node id, direction, channel).
    ports: HashMap<u32, (u32, Direction, String)>,
    /// Link id -> (bound proxy, listener).
    links: HashMap<u32, (Link, LinkListener)>,
    /// Link id -> (output node id, input node id).
    link_nodes: HashMap<u32, (u32, u32)>,
    /// Link id -> (output port id, input port id). Used to make link
    /// creation idempotent: a pair already present here is not re-created.
    link_ports: HashMap<u32, (u32, u32)>,
    /// Device ids whose `Route` subscription has already been requested.
    /// Prevents re-spamming `subscribe_params` every reconcile interval for
    /// a device that simply never reports routes. Cleared when the device
    /// global is removed.
    route_subscribed: HashSet<u32>,
}

fn node_name(state: &State, id: u32) -> Option<String> {
    state
        .objects
        .iter()
        .find(|o| o.id == id)
        .map(|o| o.name.clone())
}

fn resolve_node_id(state: &State, target: &str) -> Option<u32> {
    PwObject::find(&state.objects, target).map(|o| o.id)
}

fn apply_props(state: &State, node_id: u32, volume: Option<f64>, muted: Option<bool>) {
    let linear = volume.map(|v| v.max(0.0).powi(3) as f32);
    let bytes = build_props_pod(linear, muted);
    let Some(pod) = Pod::from_bytes(&bytes) else {
        return;
    };
    if let Some((node, _)) = state.nodes.get(&node_id) {
        node.set_param(ParamType::Props, 0, pod);
    }
}

/// Expected ACP route direction for a node object type.
///
/// Verified mapping (SPA `spa/direction.h`, mirrored by the `libspa`
/// `Direction` constants used by pipewire 0.10):
/// `SPA_DIRECTION_INPUT = 0`, `SPA_DIRECTION_OUTPUT = 1`.
/// A sink (playback endpoint) is backed by an *Output* route (direction 1,
/// e.g. `test_parse_route` in `spa.rs`: direction 1, devices [4, 5, 6]);
/// a source (capture endpoint) is backed by an *Input* route (direction 0).
/// Other object types have no device route.
fn expected_route_direction(object_type: PwObjectType) -> Option<u32> {
    match object_type {
        PwObjectType::Sink => Some(Direction::Output.as_raw()),
        PwObjectType::Source => Some(Direction::Input.as_raw()),
        _ => None,
    }
}

/// Pure route selection: among routes for one device, pick the one covering
/// `profile_device` in `expected_direction` (when known). An exact
/// `route.device == profile_device` match is preferred over a route that
/// merely lists the device in `devices`.
fn select_node_route(
    routes: &[RouteInfo],
    expected_direction: Option<u32>,
    profile_device: u32,
) -> Option<&RouteInfo> {
    let in_direction =
        |route: &RouteInfo| expected_direction.is_none_or(|expected| route.direction == expected);
    routes
        .iter()
        .find(|route| in_direction(route) && route.device == profile_device)
        .or_else(|| {
            routes
                .iter()
                .find(|route| in_direction(route) && route.devices.contains(&profile_device))
        })
}

/// Insert or replace a cached route, keyed by `(direction, index)`.
/// Input (0) and Output (1) routes may reuse the same index numbers and
/// must not overwrite each other.
fn upsert_route(routes: &mut Vec<RouteInfo>, route: RouteInfo) {
    if let Some(slot) = routes
        .iter_mut()
        .find(|r| r.direction == route.direction && r.index == route.index)
    {
        *slot = route;
    } else {
        routes.push(route);
    }
}

/// Handle a directionless `Route` NULL pod: clear the device's cached routes
/// and clear its `route_subscribed` flag so `sync_route_subscriptions`
/// immediately re-subscribes once and repopulates exact `(direction, index)`
/// routes from the server. This avoids guessing a direction for a removal that
/// carries none, and never leaves stale routes stranded behind the subscription
/// deduplication flag.
fn reset_device_routes_for_refresh(state: &mut State, device_id: u32) {
    state.routes.remove(&device_id);
    state.route_subscribed.remove(&device_id);
    sync_route_subscriptions(state);
}

fn node_route_info(state: &State, node_id: u32) -> Option<(u32, RouteInfo)> {
    let (device_id, profile_device) = *state.node_routes.get(&node_id)?;
    // Direction from the node's object type when known (Sink -> Output
    // route, Source -> Input route). `None` (object not seen yet) keeps the
    // previous direction-agnostic fallback.
    let expected_direction = state
        .objects
        .iter()
        .find(|o| o.id == node_id)
        .and_then(|o| expected_route_direction(o.object_type));
    let route = select_node_route(
        state.routes.get(&device_id)?,
        expected_direction,
        profile_device,
    )?;
    Some((device_id, route.clone()))
}

/// Whether a PipeWire global/port id from a link `info` event is resolved
/// (not `SPA_ID_INVALID` and not the zero sentinel).
fn valid_link_id(id: u32) -> bool {
    id != 0 && id != u32::MAX
}

/// Pure port-link selection for `set_route(connect)`.
///
/// * Ports without a (non-empty) audio channel are ignored.
/// * Remaining ports are considered in deterministic port-id order.
/// * An exact channel match is preferred; when no channel matches, the
///   lowest-id input port is the deterministic fallback (so `MONO` vs
///   `FL`/`FR` is only collapsed when there is no exact match).
/// * Pairs already in `existing` (links PipeWire already reported) and
///   pairs chosen twice in this call are skipped, making connect
///   idempotent.
fn select_port_links(
    out_ports: &[(u32, String)],
    in_ports: &[(u32, String)],
    existing: &[(u32, u32)],
) -> Vec<(u32, u32)> {
    let mut outs: Vec<&(u32, String)> = out_ports.iter().filter(|(_, ch)| !ch.is_empty()).collect();
    outs.sort_by_key(|(port, _)| *port);
    let mut ins: Vec<&(u32, String)> = in_ports.iter().filter(|(_, ch)| !ch.is_empty()).collect();
    ins.sort_by_key(|(port, _)| *port);
    if ins.is_empty() {
        return Vec::new();
    }
    let existing: HashSet<(u32, u32)> = existing.iter().copied().collect();
    let mut chosen: HashSet<(u32, u32)> = HashSet::new();
    let mut pairs = Vec::new();
    for (out_port, out_ch) in outs {
        let in_port = ins
            .iter()
            .find(|(_, in_ch)| in_ch == out_ch)
            .or_else(|| ins.first())
            .map(|(port, _)| *port);
        let Some(in_port) = in_port else { continue };
        let pair = (*out_port, in_port);
        if existing.contains(&pair) || !chosen.insert(pair) {
            continue;
        }
        pairs.push(pair);
    }
    pairs
}

/// Send `Disconnected` at most once per outage (until `Connected` is sent
/// again), so a persistent PipeWire outage does not spam the event channel
/// every retry.
fn send_disconnected_once(event_tx: &mpsc::Sender<PwEvent>, sent: &Cell<bool>) {
    if !sent.replace(true) {
        let _ = event_tx.send(PwEvent::Disconnected);
    }
}

/// Mark the core handshake live and announce `Connected` exactly once per
/// connection. Also re-arms the once-per-outage `Disconnected`. Returns true
/// when this call performed the transition to live.
fn mark_live(
    live: &Cell<bool>,
    disconnected_sent: &Cell<bool>,
    event_tx: &mpsc::Sender<PwEvent>,
) -> bool {
    if !live.replace(true) {
        disconnected_sent.set(false);
        let _ = event_tx.send(PwEvent::Connected);
        true
    } else {
        false
    }
}

/// Coalesce snapshot-affecting changes without blocking the PipeWire loop
/// thread. The capacity-1 channel holds at most one pending notification;
/// `try_send` never waits and repeated marks while a notification is pending
/// collapse into one coalescing window.
fn mark_snapshot_dirty(dirty_tx: &mpsc::SyncSender<()>) {
    let _ = dirty_tx.try_send(());
}

/// Apply a parsed `Props` update to an object, returning whether a field
/// actually changed. Deduplicates identical echoes (e.g. our own volume/mute
/// writes coming back) so they do not trigger another snapshot.
fn apply_props_update(obj: &mut PwObject, update: &PropUpdate) -> bool {
    let mut changed = false;
    if let Some(volume) = update.volume
        && obj.volume != Some(volume)
    {
        obj.volume = Some(volume);
        changed = true;
    }
    if let Some(muted) = update.muted
        && obj.muted != muted
    {
        obj.muted = muted;
        changed = true;
    }
    changed
}

/// Interruptible retry sleep used when (re)connecting. The command forwarder
/// runs continuously and sets the shared shutdown flag on `Shutdown` or when
/// the command channel disconnects, so short sleep slices honour it promptly
/// without hanging `App::drop`'s `join()`.
fn sleep_interruptibly(shutdown: &Arc<AtomicBool>, duration: Duration) {
    let deadline = Instant::now() + duration;
    loop {
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let remaining = deadline - now;
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

/// Forward main-thread commands into the native PipeWire loop channel and
/// flag shutdown/disconnect so the outer retry sleep observes it directly.
/// Ensures every forwarder exit path (including bridge send errors or a panic)
/// sets the shared shutdown flag so reconnect backoff and main loop exit are
/// observed and `App::drop` never hangs joining the PipeWire thread.
struct ShutdownFlagOnDrop(Arc<AtomicBool>);

impl Drop for ShutdownFlagOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn run_command_forwarder(
    command_rx: mpsc::Receiver<PwCommand>,
    bridge_tx: pw::channel::Sender<BridgeMsg>,
    shutdown: Arc<AtomicBool>,
) {
    let _flag_guard = ShutdownFlagOnDrop(Arc::clone(&shutdown));
    loop {
        match command_rx.recv() {
            Ok(PwCommand::Shutdown) => {
                shutdown.store(true, Ordering::Release);
                let _ = bridge_tx.send(BridgeMsg::Command(PwCommand::Shutdown));
                break;
            }
            Ok(cmd) => {
                if bridge_tx.send(BridgeMsg::Command(cmd)).is_err() {
                    break;
                }
            }
            Err(_) => {
                shutdown.store(true, Ordering::Release);
                let _ = bridge_tx.send(BridgeMsg::Disconnected);
                break;
            }
        }
    }
}

/// Coalesce dirty notifications over `SNAPSHOT_COALESCE_INTERVAL` before
/// asking the loop to publish one snapshot. Blocks on the notification
/// channel while idle, so it consumes no CPU when nothing changes.
fn run_snapshot_coalescer(dirty_rx: mpsc::Receiver<()>, bridge_tx: pw::channel::Sender<BridgeMsg>) {
    while dirty_rx.recv().is_ok() {
        thread::sleep(SNAPSHOT_COALESCE_INTERVAL);
        while dirty_rx.try_recv().is_ok() {}
        if bridge_tx.send(BridgeMsg::SnapshotDirty).is_err() {
            break;
        }
    }
}

/// Device ids that back an audio node, still have no route information,
/// and have not already been subscribed this connection.
fn devices_missing_routes(state: &State) -> Vec<u32> {
    let mut ids: Vec<u32> = state
        .node_device
        .values()
        .filter(|id| {
            !state.route_subscribed.contains(id)
                && !state
                    .routes
                    .get(*id)
                    .is_some_and(|routes| !routes.is_empty())
        })
        .copied()
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Subscribe `Route` on devices that back an audio node, once per device:
/// already-subscribed devices are tracked in `route_subscribed` and skipped,
/// so a device that never reports routes is not re-subscribed every
/// reconcile interval. Other devices are skipped: subscribing without
/// `Route` support is fatal on some devices. The subscription persists, so
/// routes arriving (or being removed) later still update the cache.
fn sync_route_subscriptions(state: &mut State) {
    for device_id in devices_missing_routes(state) {
        if let Some((device, _)) = state.devices.get(&device_id) {
            let device = device.clone();
            device.subscribe_params(&[ParamType::Route]);
            state.route_subscribed.insert(device_id);
        }
    }
}

/// Rate-limited warning that a device-backed node could not be mirrored.
fn warn_route_miss(state: &State, node_id: u32) {
    const WARN_INTERVAL: Duration = Duration::from_secs(10);
    let now = Instant::now();
    if state
        .last_route_warn
        .get()
        .is_some_and(|last| now.duration_since(last) < WARN_INTERVAL)
    {
        return;
    }
    state.last_route_warn.set(Some(now));
    log::warn!("no device route resolved for node {node_id}; volume/mute mirror skipped");
}

/// Mirror a volume/mute change onto the device route backing a hardware node, so
/// the session manager observes it. No-op for nodes without a device route.
fn apply_route(state: &State, node_id: u32, volume: Option<f64>, muted: Option<bool>) {
    let Some((device_id, route)) = node_route_info(state, node_id) else {
        if state.node_device.contains_key(&node_id) {
            warn_route_miss(state, node_id);
        }
        return;
    };
    let linear = volume.map(|v| v.max(0.0).powi(3) as f32);
    let bytes = build_route_pod(&route, linear, muted);
    let Some(pod) = Pod::from_bytes(&bytes) else {
        return;
    };
    match state.devices.get(&device_id) {
        Some((device, _)) => device.set_param(ParamType::Route, 0, pod),
        None => warn_route_miss(state, node_id),
    }
}

fn compute_edges(state: &State) -> Vec<(String, String)> {
    state
        .link_nodes
        .values()
        .filter_map(|(out_id, in_id)| {
            let out = node_name(state, *out_id)?;
            let inn = node_name(state, *in_id)?;
            Some((out, inn))
        })
        .collect()
}

fn handle_command(
    state: &mut State,
    core: &pw::core::Core,
    registry: &pw::registry::Registry,
    cmd: PwCommand,
) {
    match cmd {
        PwCommand::Shutdown => {}
        PwCommand::Volume { target, volume } => {
            if let Some(id) = resolve_node_id(state, &target) {
                apply_props(state, id, Some(volume), None);
                apply_route(state, id, Some(volume), None);
            }
        }
        PwCommand::Mute { target, muted } => {
            if let Some(id) = resolve_node_id(state, &target) {
                apply_props(state, id, None, Some(muted));
                apply_route(state, id, None, Some(muted));
            }
        }
        PwCommand::Route {
            stream,
            sink,
            connect,
        } => set_route(state, core, registry, &stream, &sink, connect),
    }
}

fn set_route(
    state: &mut State,
    core: &pw::core::Core,
    registry: &pw::registry::Registry,
    stream: &str,
    sink: &str,
    connect: bool,
) {
    let Some(stream_id) = resolve_node_id(state, stream) else {
        return;
    };
    let Some(sink_id) = resolve_node_id(state, sink) else {
        return;
    };

    if connect {
        let out_ports: Vec<(u32, String)> = state
            .ports
            .iter()
            .filter(|(_, (node, dir, _))| *node == stream_id && *dir == Direction::Output)
            .map(|(port, (_, _, ch))| (*port, ch.clone()))
            .collect();
        let in_ports: Vec<(u32, String)> = state
            .ports
            .iter()
            .filter(|(_, (node, dir, _))| *node == sink_id && *dir == Direction::Input)
            .map(|(port, (_, _, ch))| (*port, ch.clone()))
            .collect();

        // Idempotent connect: skip (output, input) port pairs PipeWire has
        // already reported as links. Selection is deterministic (sorted by
        // port id, exact channel first).
        let existing_pairs: Vec<(u32, u32)> = state.link_ports.values().copied().collect();
        for (out_port, in_port) in select_port_links(&out_ports, &in_ports, &existing_pairs) {
            let mut props = pw::properties::PropertiesBox::new();
            props.insert("link.output.node", stream_id.to_string());
            props.insert("link.output.port", out_port.to_string());
            props.insert("link.input.node", sink_id.to_string());
            props.insert("link.input.port", in_port.to_string());
            props.insert("link.passive", "true");
            props.insert("object.linger", "true");
            let _ = core.create_object::<Link>("link-factory", &props);
        }
    } else {
        let mut to_destroy: Vec<u32> = state
            .link_nodes
            .iter()
            .filter(|(_, (out_id, in_id))| *out_id == stream_id && *in_id == sink_id)
            .map(|(link_id, _)| *link_id)
            .collect();
        to_destroy.sort_unstable();
        for link_id in to_destroy {
            // Do not remove `link_nodes`/`links`/`link_ports` optimistically:
            // if `destroy_global` fails the link is still alive and must stay
            // tracked. Entries are removed in the `global_remove` callback
            // when PipeWire confirms the removal.
            if let Err(e) = registry.destroy_global(link_id).into_result() {
                log::warn!("failed to destroy PipeWire link {link_id}: {e}");
            }
        }
    }
}

fn media_class(props: Option<&pw::spa::utils::dict::DictRef>) -> &str {
    props.and_then(|p| p.get("media.class")).unwrap_or("")
}

fn object_type_for(media_class: &str) -> Option<PwObjectType> {
    if media_class.contains("Audio/Sink") {
        Some(PwObjectType::Sink)
    } else if media_class.contains("Audio/Source") {
        Some(PwObjectType::Source)
    } else if media_class.contains("Stream") && media_class.contains("Audio") {
        Some(PwObjectType::Stream)
    } else {
        None
    }
}

fn app_name(props: Option<&pw::spa::utils::dict::DictRef>) -> Option<String> {
    let props = props?;
    for key in [
        "application.name",
        "application.process.binary",
        "node.nick",
        "media.name",
    ] {
        if let Some(value) = props.get(key)
            && !value.is_empty()
        {
            return Some(value.to_string());
        }
    }
    None
}

pub fn spawn(
    event_tx: mpsc::Sender<PwEvent>,
    command_rx: mpsc::Receiver<PwCommand>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        // Shared shutdown flag, created OUTSIDE the reconnect loop so every
        // failure/backoff path can observe `PwCommand::Shutdown`. Without
        // this, `App::drop` (send Shutdown + join) hangs forever while
        // PipeWire is unreachable.
        let shutdown_flag = Arc::new(AtomicBool::new(false));

        // Native PipeWire loop channel: a pipe (with owned fds) registered on
        // the loop with `add_io`; senders wake the loop without polling.
        let (bridge_tx, mut bridge_rx) = pw::channel::channel::<BridgeMsg>();

        let forwarder_tx = bridge_tx.clone();
        let forwarder_shutdown = Arc::clone(&shutdown_flag);
        let forwarder = thread::spawn(move || {
            run_command_forwarder(command_rx, forwarder_tx, forwarder_shutdown);
        });

        // Capacity-1 notification channel coalesces snapshot changes; the
        // coalescer thread blocks while idle and publishes through the loop
        // channel after a short coalescing window.
        let (dirty_tx, dirty_rx) = mpsc::sync_channel::<()>(1);
        let coalescer = thread::spawn(move || {
            run_snapshot_coalescer(dirty_rx, bridge_tx);
        });

        // `Disconnected` is announced once per outage, not per retry.
        let disconnected_sent = Rc::new(Cell::new(false));
        loop {
            if shutdown_flag.load(Ordering::Acquire) {
                break;
            }
            pw::init();

            let mainloop = match pw::main_loop::MainLoopRc::new(None) {
                Ok(ml) => ml,
                Err(_) => {
                    send_disconnected_once(&event_tx, &disconnected_sent);
                    sleep_interruptibly(&shutdown_flag, Duration::from_secs(2));
                    if shutdown_flag.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                }
            };

            let context = match pw::context::ContextRc::new(&mainloop, None) {
                Ok(ctx) => ctx,
                Err(_) => {
                    send_disconnected_once(&event_tx, &disconnected_sent);
                    sleep_interruptibly(&shutdown_flag, Duration::from_secs(2));
                    if shutdown_flag.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                }
            };

            let core = match context.connect_rc(None) {
                Ok(c) => c,
                Err(_) => {
                    send_disconnected_once(&event_tx, &disconnected_sent);
                    sleep_interruptibly(&shutdown_flag, Duration::from_secs(2));
                    if shutdown_flag.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                }
            };

            let registry = match core.get_registry_rc() {
                Ok(r) => r,
                Err(_) => {
                    send_disconnected_once(&event_tx, &disconnected_sent);
                    sleep_interruptibly(&shutdown_flag, Duration::from_secs(2));
                    if shutdown_flag.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                }
            };

            // NOTE: no `Connected` yet. `connect_rc` is lazy; liveness is
            // only confirmed when the core `info` (handshake) or `done`
            // (sync roundtrip) event arrives — see the core listener below.

            let state: Rc<RefCell<State>> = Rc::new(RefCell::new(State::default()));

            // Listener callbacks capture `Weak` references: `State` stores
            // the node/device/link listeners, so strong `Rc` captures in
            // those callbacks would form a reference cycle leaking the
            // whole `State` (and its proxies) on every reconnect.
            let state_global_weak = Rc::downgrade(&state);
            let state_remove_weak = Rc::downgrade(&state);
            let registry_global = registry.clone();
            let dirty_tx_global = dirty_tx.clone();
            let dirty_tx_remove = dirty_tx.clone();

            let _reg_listener = registry
                .add_listener_local()
                .global(move |global| match global.type_ {
                    ObjectType::Node => {
                        let Some(state_global) = state_global_weak.upgrade() else {
                            return;
                        };
                        let Some(object_type) = object_type_for(media_class(global.props)) else {
                            return;
                        };
                        let node_id = global.id;
                        let name = global
                            .props
                            .and_then(|p| p.get("node.name"))
                            .unwrap_or("")
                            .to_string();

                        // `device.id` is available here (endpoints only); the route
                        // selector `card.profile.device` arrives via `info` below.
                        let is_endpoint = object_type != PwObjectType::Stream;
                        let device_id = if is_endpoint {
                            global
                                .props
                                .and_then(|p| p.get("device.id"))
                                .and_then(|v| v.parse::<u32>().ok())
                        } else {
                            None
                        };

                        let description = if object_type == PwObjectType::Stream {
                            match app_name(global.props) {
                                Some(app) => format!("{app} ({name})"),
                                None => name.clone(),
                            }
                        } else {
                            global
                                .props
                                .and_then(|p| p.get("node.description"))
                                .unwrap_or(&name)
                                .to_string()
                        };

                        let changed = {
                            let mut s = state_global.borrow_mut();
                            let changed =
                                if let Some(obj) = s.objects.iter_mut().find(|o| o.id == node_id) {
                                    let mut changed = false;
                                    if obj.object_type != object_type {
                                        obj.object_type = object_type;
                                        changed = true;
                                    }
                                    if obj.name != name {
                                        obj.name = name.clone();
                                        changed = true;
                                    }
                                    if obj.description != description {
                                        obj.description = description.clone();
                                        changed = true;
                                    }
                                    changed
                                } else {
                                    s.objects.push(PwObject {
                                        id: node_id,
                                        object_type,
                                        name: name.clone(),
                                        description: description.clone(),
                                        volume: None,
                                        muted: false,
                                    });
                                    true
                                };
                            if let Some(device_id) = device_id {
                                s.node_device.insert(node_id, device_id);
                            }
                            sync_route_subscriptions(&mut s);
                            changed
                        };
                        if changed {
                            mark_snapshot_dirty(&dirty_tx_global);
                        }

                        let node: Node = match registry_global.bind(global) {
                            Ok(n) => n,
                            Err(_) => return,
                        };

                        let state_info = Rc::downgrade(&state_global);
                        let state_param = Rc::downgrade(&state_global);
                        let dirty_tx_param = dirty_tx_global.clone();
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                if !is_endpoint {
                                    return;
                                }
                                let Some(state_info) = state_info.upgrade() else {
                                    return;
                                };
                                let Some(props) = info.props() else { return };
                                let device =
                                    props.get("device.id").and_then(|v| v.parse::<u32>().ok());
                                let profile_device = props
                                    .get("card.profile.device")
                                    .and_then(|v| v.parse::<u32>().ok());
                                let mut s = state_info.borrow_mut();
                                if let Some(device) = device {
                                    s.node_device.insert(node_id, device);
                                }
                                if let (Some(device), Some(profile_device)) =
                                    (device, profile_device)
                                {
                                    s.node_routes.insert(node_id, (device, profile_device));
                                }
                                sync_route_subscriptions(&mut s);
                            })
                            .param(move |_seq, ptype, _index, _next, pod| {
                                if ptype != ParamType::Props {
                                    return;
                                }
                                let Some(pod) = pod else { return };
                                let Some(state_param) = state_param.upgrade() else {
                                    return;
                                };
                                let Some(update) = parse_props_volume(pod) else {
                                    return;
                                };
                                let mut s = state_param.borrow_mut();
                                let changed = s
                                    .objects
                                    .iter_mut()
                                    .find(|o| o.id == node_id)
                                    .is_some_and(|obj| apply_props_update(obj, &update));
                                drop(s);
                                if changed {
                                    mark_snapshot_dirty(&dirty_tx_param);
                                }
                            })
                            .register();
                        node.subscribe_params(&[ParamType::Props]);
                        state_global
                            .borrow_mut()
                            .nodes
                            .insert(node_id, (node, listener));
                    }
                    ObjectType::Port => {
                        let Some(state_global) = state_global_weak.upgrade() else {
                            return;
                        };
                        let node_id = global
                            .props
                            .and_then(|p| p.get("node.id"))
                            .and_then(|v| v.parse::<u32>().ok());
                        let direction = match global.props.and_then(|p| p.get("port.direction")) {
                            Some("in") => Direction::Input,
                            Some("out") => Direction::Output,
                            _ => return,
                        };
                        // Only audio ports participate in routing. Ports
                        // without a non-empty `audio.channel` (control,
                        // MIDI, ...) are not stored, so link selection never
                        // collapses them into an arbitrary fallback.
                        let Some(channel) = global
                            .props
                            .and_then(|p| p.get("audio.channel"))
                            .filter(|ch| !ch.is_empty())
                        else {
                            return;
                        };
                        let channel = channel.to_string();
                        if let Some(node_id) = node_id {
                            state_global
                                .borrow_mut()
                                .ports
                                .insert(global.id, (node_id, direction, channel));
                        }
                    }
                    ObjectType::Link => {
                        let Some(state_global) = state_global_weak.upgrade() else {
                            return;
                        };
                        let link: Link = match registry_global.bind(global) {
                            Ok(l) => l,
                            Err(_) => return,
                        };
                        let link_id = global.id;

                        // Populate the link's endpoint node ids from its props
                        // immediately. `set_route` writes `link.output.node` and
                        // `link.input.node` as numeric ids, so this is
                        // authoritative for links we create and makes routes
                        // visible without waiting for the link `info` event.
                        let props_nodes = global.props.and_then(|p| {
                            let out = p.get("link.output.node")?.parse::<u32>().ok()?;
                            let inn = p.get("link.input.node")?.parse::<u32>().ok()?;
                            Some((out, inn))
                        });
                        if let Some((out, inn)) = props_nodes {
                            let changed = {
                                let mut s = state_global.borrow_mut();
                                s.link_nodes.insert(link_id, (out, inn)) != Some((out, inn))
                            };
                            if changed {
                                mark_snapshot_dirty(&dirty_tx_global);
                            }
                        }
                        // Same for the endpoint port pair (`link.output.port`
                        // / `link.input.port`), used for idempotent connect.
                        let props_ports = global.props.and_then(|p| {
                            let out_port = p.get("link.output.port")?.parse::<u32>().ok()?;
                            let in_port = p.get("link.input.port")?.parse::<u32>().ok()?;
                            Some((out_port, in_port))
                        });
                        if let Some((out_port, in_port)) = props_ports {
                            state_global
                                .borrow_mut()
                                .link_ports
                                .insert(link_id, (out_port, in_port));
                        }

                        let state_link = Rc::downgrade(&state_global);
                        let dirty_tx_link = dirty_tx_global.clone();
                        let listener = link
                            .add_listener_local()
                            .info(move |info| {
                                let Some(state_link) = state_link.upgrade() else {
                                    return;
                                };
                                let out = info.output_node_id();
                                let inn = info.input_node_id();
                                // Ignore unresolved endpoints (`SPA_ID_INVALID`
                                // and zero) so a premature info event doesn't
                                // overwrite the resolved ids.
                                let mut s = state_link.borrow_mut();
                                let mut changed = false;
                                if valid_link_id(out) && valid_link_id(inn) {
                                    let pair = (out, inn);
                                    if s.link_nodes.get(&link_id).copied() != Some(pair) {
                                        s.link_nodes.insert(link_id, pair);
                                        changed = true;
                                    }
                                }
                                let out_port = info.output_port_id();
                                let in_port = info.input_port_id();
                                if valid_link_id(out_port) && valid_link_id(in_port) {
                                    s.link_ports.insert(link_id, (out_port, in_port));
                                }
                                drop(s);
                                if changed {
                                    mark_snapshot_dirty(&dirty_tx_link);
                                }
                            })
                            .register();
                        state_global
                            .borrow_mut()
                            .links
                            .insert(link_id, (link, listener));
                    }
                    ObjectType::Device => {
                        let Some(state_global) = state_global_weak.upgrade() else {
                            return;
                        };
                        let device_id = global.id;
                        let device: Device = match registry_global.bind(global) {
                            Ok(d) => d,
                            Err(_) => return,
                        };

                        // Route subscription is handled by `sync_route_subscriptions`.
                        let device = Rc::new(device);
                        let state_route = Rc::downgrade(&state_global);
                        let listener = device
                            .add_listener_local()
                            .param(move |_seq, ptype, _index, _next, pod| {
                                if ptype != ParamType::Route {
                                    return;
                                }
                                let Some(state_route) = state_route.upgrade() else {
                                    return;
                                };
                                let mut s = state_route.borrow_mut();
                                match pod {
                                    Some(pod) => {
                                        let Some(route) = parse_route(pod) else {
                                            return;
                                        };
                                        upsert_route(s.routes.entry(device_id).or_default(), route);
                                    }
                                    None => {
                                        // NULL Route pod has no direction, so do
                                        // not guess-remove by index. Refresh this
                                        // device's route set once via re-subscription.
                                        reset_device_routes_for_refresh(&mut s, device_id);
                                    }
                                }
                            })
                            .register();
                        let mut s = state_global.borrow_mut();
                        s.devices.insert(device_id, (device, listener));
                        sync_route_subscriptions(&mut s);
                    }
                    _ => {}
                })
                .global_remove(move |id| {
                    let Some(state_remove) = state_remove_weak.upgrade() else {
                        return;
                    };
                    let changed = {
                        let mut s = state_remove.borrow_mut();
                        let objects_before = s.objects.len();
                        s.objects.retain(|o| o.id != id);
                        let object_removed = s.objects.len() != objects_before;
                        let link_removed = s.links.remove(&id).is_some();
                        let link_nodes_removed = s.link_nodes.remove(&id).is_some();
                        s.nodes.remove(&id);
                        s.devices.remove(&id);
                        s.routes.remove(&id);
                        s.route_subscribed.remove(&id);
                        s.node_device.remove(&id);
                        // If a *device* was removed, drop every node mapping and
                        // route subscription that referenced it (global ids are
                        // unique across object types, so this cannot hit an
                        // unrelated node).
                        s.node_device.retain(|_, device| *device != id);
                        s.node_routes.remove(&id);
                        s.node_routes.retain(|_, (device, _)| *device != id);
                        s.ports.remove(&id);
                        s.ports.retain(|_, (node, _, _)| *node != id);
                        s.link_ports.remove(&id);
                        object_removed || link_removed || link_nodes_removed
                    };
                    if changed {
                        mark_snapshot_dirty(&dirty_tx_remove);
                    }
                })
                .register();

            // Liveness is a core protocol handshake signal (`info`/`done`,
            // below), NOT "at least one audio object exists": a healthy
            // PipeWire with zero audio nodes must not be treated as down.
            let live = Rc::new(Cell::new(false));

            // Attach the native loop channel: commands wake the loop exactly
            // when sent, and coalesced snapshot notifications publish here.
            // Reuse the outer-loop shutdown flag so Shutdown/Disconnect stop
            // both this loop and any later retry.
            let state_bridge = state.clone();
            let core_bridge = core.clone();
            let registry_bridge = registry.clone();
            let event_tx_bridge = event_tx.clone();
            let shutdown_bridge = Arc::clone(&shutdown_flag);
            let mainloop_bridge = mainloop.downgrade();
            let attached = bridge_rx.attach(mainloop.loop_(), move |msg: BridgeMsg| match msg {
                BridgeMsg::Command(PwCommand::Shutdown) | BridgeMsg::Disconnected => {
                    shutdown_bridge.store(true, Ordering::Release);
                    if let Some(ml) = mainloop_bridge.upgrade() {
                        ml.quit();
                    }
                }
                BridgeMsg::Command(cmd) => {
                    handle_command(
                        &mut state_bridge.borrow_mut(),
                        &core_bridge,
                        &registry_bridge,
                        cmd,
                    );
                }
                BridgeMsg::SnapshotDirty => {
                    let s = state_bridge.borrow();
                    let _ = event_tx_bridge.send(PwEvent::ObjectsUpdated {
                        objects: s.objects.clone(),
                        edges: compute_edges(&s),
                    });
                }
            });

            let state_reconcile = state.clone();
            let reconcile_timer = mainloop.loop_().add_timer(move |_| {
                let mut s = state_reconcile.borrow_mut();
                sync_route_subscriptions(&mut s);
            });
            reconcile_timer.update_timer(
                Some(ROUTE_RECONCILE_INTERVAL),
                Some(ROUTE_RECONCILE_INTERVAL),
            );

            // `connect_rc` connects lazily, so a successful connection does
            // not prove a live server. Liveness = core handshake: the core
            // `info` event (emitted when first bound / on hello) or the
            // `done` event answering our `sync` roundtrip. Quit and retry
            // only if neither arrives within STARTUP_TIMEOUT — a healthy
            // server with zero audio objects stays connected. `Connected`
            // is sent once, when liveness is first confirmed.
            let mainloop_weak = mainloop.downgrade();
            let live_watchdog = live.clone();
            let watchdog_weak = mainloop.downgrade();
            let watchdog = mainloop.loop_().add_timer(move |_| {
                if !live_watchdog.get()
                    && let Some(ml) = watchdog_weak.upgrade()
                {
                    ml.quit();
                }
            });
            watchdog.update_timer(Some(STARTUP_TIMEOUT), None);

            let live_info = live.clone();
            let disconnected_info = disconnected_sent.clone();
            let event_tx_info = event_tx.clone();
            let dirty_tx_info = dirty_tx.clone();
            let live_done = live.clone();
            let disconnected_done = disconnected_sent.clone();
            let event_tx_done = event_tx.clone();
            let dirty_tx_done = dirty_tx.clone();
            let event_tx_conn = event_tx.clone();
            let disconnected_conn = disconnected_sent.clone();
            let _core_listener = core
                .add_listener_local()
                .info(move |_info| {
                    if mark_live(&live_info, &disconnected_info, &event_tx_info) {
                        mark_snapshot_dirty(&dirty_tx_info);
                    }
                })
                .done(move |_id, _seq| {
                    if mark_live(&live_done, &disconnected_done, &event_tx_done) {
                        mark_snapshot_dirty(&dirty_tx_done);
                    }
                })
                .error(move |_id, _seq, _res, _msg| {
                    send_disconnected_once(&event_tx_conn, &disconnected_conn);
                    if let Some(ml) = mainloop_weak.upgrade() {
                        ml.quit();
                    }
                })
                .register();
            // Roundtrip barrier: `done` for this seq proves the server is
            // answering even if `info` is not delivered.
            if let Err(e) = core.sync(0) {
                log::warn!("PipeWire core sync failed: {e}");
            }

            if shutdown_flag.load(Ordering::Acquire) {
                break;
            }

            let run_result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| mainloop.run()));
            if run_result.is_err() {
                log::error!("PipeWire main loop panicked; reconnecting");
            }

            // Detach the loop channel source now that the loop has stopped,
            // keeping the receiver for the next connection attempt.
            bridge_rx = attached.deattach();

            // Belt-and-suspenders against listener/`State` cycles: drop all
            // bound proxies and listeners stored in `State` now that the
            // loop has stopped (the `Weak` captures are the primary fix).
            {
                let mut s = state.borrow_mut();
                s.nodes.clear();
                s.devices.clear();
                s.links.clear();
                s.link_nodes.clear();
                s.link_ports.clear();
                s.ports.clear();
                s.routes.clear();
                s.route_subscribed.clear();
                s.node_device.clear();
                s.node_routes.clear();
                s.objects.clear();
            }

            send_disconnected_once(&event_tx, &disconnected_sent);
            if shutdown_flag.load(Ordering::Acquire) {
                break;
            }
        }

        // Stop the helper threads cleanly: dropping the last dirty sender
        // unblocks the coalescer, and on shutdown/disconnect the forwarder
        // has already exited (or is finishing its wake-up send).
        drop(dirty_tx);
        let _ = coalescer.join();
        let _ = forwarder.join();
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(id: u32, name: &str, volume: Option<f64>) -> PwObject {
        PwObject {
            id,
            object_type: PwObjectType::Sink,
            name: name.into(),
            description: name.into(),
            volume,
            muted: false,
        }
    }

    #[test]
    fn test_resolve_node_id() {
        let state = State {
            objects: vec![
                obj(1, "alsa_output.hdmi", Some(0.5)),
                obj(2, "alsa_input.usb", Some(0.8)),
            ],
            ..Default::default()
        };
        assert_eq!(resolve_node_id(&state, "1"), Some(1));
        assert_eq!(resolve_node_id(&state, "alsa_output.hdmi"), Some(1));
        // Exact-only resolution: a substring must not resolve (it could
        // silently pick the wrong node).
        assert_eq!(resolve_node_id(&state, "hdmi"), None);
        assert_eq!(resolve_node_id(&state, "missing"), None);
    }

    #[test]
    fn test_resolve_node_id_prefers_exact_over_substring() {
        // The media-sink's name contains the sink's name as a substring, so a
        // substring-first lookup would resolve the sink to the media-sink.
        let state = State {
            objects: vec![
                obj(1, "output.media-sink_alsa_output.hdmi", Some(0.5)),
                obj(2, "alsa_output.hdmi", Some(0.5)),
            ],
            ..Default::default()
        };
        assert_eq!(resolve_node_id(&state, "alsa_output.hdmi"), Some(2));
        assert_eq!(
            resolve_node_id(&state, "output.media-sink_alsa_output.hdmi"),
            Some(1)
        );
    }

    #[test]
    fn test_object_type_for() {
        assert_eq!(object_type_for("Audio/Sink"), Some(PwObjectType::Sink));
        assert_eq!(object_type_for("Audio/Source"), Some(PwObjectType::Source));
        assert_eq!(
            object_type_for("Stream/Input/Audio"),
            Some(PwObjectType::Stream)
        );
        assert_eq!(object_type_for("Video/Source"), None);
        assert_eq!(object_type_for(""), None);
    }

    #[test]
    fn test_compute_edges() {
        let mut state = State {
            objects: vec![obj(1, "sink", Some(0.5)), obj(2, "stream", Some(0.8))],
            ..Default::default()
        };
        state.link_nodes.insert(10, (2, 1));
        assert_eq!(
            compute_edges(&state),
            vec![("stream".to_string(), "sink".to_string())]
        );
    }

    /// #feature PW-VOL — a node is matched to the route that covers its ACP
    /// profile device, so multi-route devices (e.g. HDMI) resolve correctly.
    #[test]
    fn test_node_route_info_matches_profile_device() {
        let mut state = State::default();
        // Node 165 is a Sink, so its route is the Output route (direction 1).
        state.objects.push(obj(165, "alsa_output.hdmi", None));
        state.node_routes.insert(165, (73, 4));
        state.routes.insert(
            73,
            vec![
                // Competing Input route with the same index/device must be
                // skipped for a Sink node.
                RouteInfo {
                    index: 0,
                    direction: 0,
                    device: 4,
                    devices: vec![4, 5, 6],
                },
                RouteInfo {
                    index: 0,
                    direction: 1,
                    device: 4,
                    devices: vec![4, 5, 6],
                },
                RouteInfo {
                    index: 1,
                    direction: 1,
                    device: 7,
                    devices: vec![7, 8, 9],
                },
            ],
        );

        let (device_id, route) = node_route_info(&state, 165).expect("route resolved");
        assert_eq!(device_id, 73);
        assert_eq!(route.index, 0);
        assert!(node_route_info(&state, 999).is_none());
    }

    /// #feature PW-VOL — missing-route devices backing a node, de-duplicated.
    #[test]
    fn test_devices_missing_routes() {
        let mut state = State::default();
        state.node_device.insert(10, 100);
        state.node_device.insert(11, 100);
        state.node_device.insert(12, 200);
        state.routes.insert(
            100,
            vec![RouteInfo {
                index: 0,
                direction: 1,
                device: 0,
                devices: vec![0],
            }],
        );
        assert_eq!(devices_missing_routes(&state), vec![200]);

        // A device with an empty route list still needs (re)subscribing.
        state.routes.insert(200, vec![]);
        assert_eq!(devices_missing_routes(&state), vec![200]);

        // Duplicate node -> device mappings are collapsed.
        state.node_device.insert(13, 200);
        assert_eq!(devices_missing_routes(&state), vec![200]);

        // Already-subscribed devices are not reported missing again, so
        // `sync_route_subscriptions` does not re-spam them every interval.
        state.route_subscribed.insert(200);
        assert_eq!(devices_missing_routes(&state), Vec::<u32>::new());
    }

    fn route(index: u32, direction: u32, device: u32, devices: &[u32]) -> RouteInfo {
        RouteInfo {
            index,
            direction,
            device,
            devices: devices.to_vec(),
        }
    }

    /// #feature ACT-ROUTE — verified direction mapping: Sink (playback) uses
    /// the Output route (1), Source (capture) the Input route (0).
    #[test]
    fn test_expected_route_direction() {
        assert_eq!(
            expected_route_direction(PwObjectType::Sink),
            Some(Direction::Output.as_raw())
        );
        assert_eq!(
            expected_route_direction(PwObjectType::Source),
            Some(Direction::Input.as_raw())
        );
        assert_eq!(expected_route_direction(PwObjectType::Stream), None);
        assert_eq!(expected_route_direction(PwObjectType::Unknown), None);
    }

    /// #feature PW-VOL — exact `route.device` beats a mere `devices`
    /// containment, and direction is honoured.
    #[test]
    fn test_select_node_route_prefers_exact_device_and_direction() {
        let routes = vec![
            route(0, 1, 99, &[4]),   // Output, contains but not exact
            route(1, 1, 4, &[4, 5]), // Output, exact
            route(2, 0, 4, &[4]),    // Input, exact but wrong direction
        ];
        let picked = select_node_route(&routes, Some(Direction::Output.as_raw()), 4)
            .expect("output exact route");
        assert_eq!(picked.index, 1);

        let picked_input = select_node_route(&routes, Some(Direction::Input.as_raw()), 4)
            .expect("input exact route");
        assert_eq!(picked_input.index, 2);

        // No exact device anywhere: containment in the right direction wins.
        let routes = vec![route(0, 1, 99, &[4]), route(1, 0, 4, &[4])];
        let picked = select_node_route(&routes, Some(Direction::Output.as_raw()), 4)
            .expect("output containing route");
        assert_eq!(picked.index, 0);

        assert!(select_node_route(&routes, Some(Direction::Output.as_raw()), 123).is_none());
    }

    /// #feature PW-VOL — route cache is keyed by (direction, index): Input
    /// and Output routes with the same index coexist; removal is precise.
    #[test]
    fn test_upsert_route_and_null_pod_reset_enables_resubscribe() {
        let mut routes = vec![route(0, 1, 4, &[4])];
        upsert_route(&mut routes, route(0, 0, 7, &[7]));
        assert_eq!(routes.len(), 2, "same index, different direction coexists");

        upsert_route(&mut routes, route(0, 1, 8, &[8]));
        assert_eq!(routes.len(), 2, "same direction+index replaces");
        assert_eq!(routes.iter().find(|r| r.direction == 1).unwrap().device, 8);

        // NULL pod refresh clears only this device's routes and unmarks its
        // subscription so `devices_missing_routes` schedules a re-subscribe.
        let mut state = State::default();
        state.node_device.insert(10, 1);
        state.node_device.insert(11, 2);
        state.routes.insert(1, routes);
        state.routes.insert(2, vec![route(0, 1, 9, &[9])]);
        state.route_subscribed.extend([1, 2]);
        assert!(devices_missing_routes(&state).is_empty());

        reset_device_routes_for_refresh(&mut state, 1);
        assert!(!state.routes.contains_key(&1));
        assert!(state.routes.contains_key(&2), "other device untouched");
        assert_eq!(devices_missing_routes(&state), vec![1]);
    }

    /// #feature ACT-ROUTE — port-link selection is deterministic (sorted by
    /// port id), audio-only, prefers exact channels, and is idempotent
    /// against existing links.
    #[test]
    fn test_select_port_links_deterministic_audio_only_idempotent() {
        let out_ports = vec![
            (30u32, "FR".to_string()),
            (10, "FL".to_string()),
            (20, String::new()), // non-audio: filtered
        ];
        let in_ports = vec![(12u32, "FR".to_string()), (11, "FL".to_string())];
        // (10, 11) already exists as a link.
        let pairs = select_port_links(&out_ports, &in_ports, &[(10, 11)]);
        assert_eq!(pairs, vec![(30, 12)]);

        // No existing links: both exact-channel pairs, sorted by out port id.
        let pairs = select_port_links(&out_ports, &in_ports, &[]);
        assert_eq!(pairs, vec![(10, 11), (30, 12)]);

        // No exact channel match: deterministic fallback to the lowest
        // input port id.
        let out_mono = vec![(5u32, "MONO".to_string())];
        let in_stereo = vec![(9u32, "FR".to_string()), (7, "FL".to_string())];
        assert_eq!(select_port_links(&out_mono, &in_stereo, &[]), vec![(5, 7)]);

        // Exact channel beats the deterministic fallback.
        let in_with_mono = vec![(9u32, "FR".to_string()), (12, "MONO".to_string())];
        assert_eq!(
            select_port_links(&out_mono, &in_with_mono, &[]),
            vec![(5, 12)]
        );

        // No audio input ports: nothing to link.
        assert!(select_port_links(&out_mono, &[(3, String::new())], &[]).is_empty());
    }

    /// #feature PW-VOL — `Connected` is announced once per connection and
    /// `Disconnected` once per outage.
    #[test]
    fn test_mark_live_and_disconnected_once() {
        let (tx, rx) = mpsc::channel();
        let live = Cell::new(false);
        let disconnected_sent = Cell::new(false);
        mark_live(&live, &disconnected_sent, &tx);
        mark_live(&live, &disconnected_sent, &tx);
        assert!(matches!(rx.try_recv(), Ok(PwEvent::Connected)));
        assert!(rx.try_recv().is_err(), "Connected sent exactly once");

        send_disconnected_once(&tx, &disconnected_sent);
        send_disconnected_once(&tx, &disconnected_sent);
        assert!(matches!(rx.try_recv(), Ok(PwEvent::Disconnected)));
        assert!(rx.try_recv().is_err(), "Disconnected sent exactly once");

        // A fresh handshake re-arms the once-per-outage Disconnected.
        let live2 = Cell::new(false);
        mark_live(&live2, &disconnected_sent, &tx);
        send_disconnected_once(&tx, &disconnected_sent);
        assert!(matches!(rx.try_recv(), Ok(PwEvent::Connected)));
        assert!(matches!(rx.try_recv(), Ok(PwEvent::Disconnected)));
    }

    /// Shutdown during a failed-connection backoff is honoured promptly
    /// (regression: `App::drop` + `join()` must not hang).
    #[test]
    fn test_sleep_interruptibly_honours_shutdown() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let setter_flag = Arc::clone(&shutdown);
        let setter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            setter_flag.store(true, Ordering::Release);
        });
        let started = Instant::now();
        sleep_interruptibly(&shutdown, Duration::from_secs(30));
        let elapsed = started.elapsed();
        setter.join().unwrap();
        assert!(shutdown.load(Ordering::Acquire));
        assert!(elapsed < Duration::from_secs(1));
    }

    fn props_update(volume: Option<f64>, muted: Option<bool>) -> PropUpdate {
        PropUpdate { volume, muted }
    }

    /// #feature PW-VOL — identical Props echoes do not count as a change, so
    /// they cannot trigger redundant snapshots; actual changes do.
    #[test]
    fn test_apply_props_update_deduplicates_unchanged_values() {
        let mut object = obj(1, "sink", Some(0.5));
        assert!(!apply_props_update(
            &mut object,
            &props_update(Some(0.5), None)
        ));
        assert!(!apply_props_update(
            &mut object,
            &props_update(None, Some(false))
        ));
        assert_eq!(object.volume, Some(0.5));
        assert!(!object.muted);

        assert!(apply_props_update(
            &mut object,
            &props_update(Some(0.75), None)
        ));
        assert_eq!(object.volume, Some(0.75));
        assert!(apply_props_update(
            &mut object,
            &props_update(None, Some(true))
        ));
        assert!(object.muted);
        assert!(!apply_props_update(
            &mut object,
            &props_update(Some(0.75), Some(true))
        ));
    }

    /// Snapshot dirty notifications coalesce while pending and never block.
    #[test]
    fn test_mark_snapshot_dirty_coalesces_without_blocking() {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        mark_snapshot_dirty(&tx);
        // Second mark while one token is already pending is dropped, not
        // blocked.
        mark_snapshot_dirty(&tx);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());

        // Once drained, a new change can be queued again.
        mark_snapshot_dirty(&tx);
        assert!(rx.try_recv().is_ok());
    }

    fn wpctl_volume(id: u32) -> Option<f64> {
        let out = std::process::Command::new("wpctl")
            .args(["get-volume", &id.to_string()])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        // Output is "Volume: 0.52" or "Volume: 0.52 [MUTED]".
        text.split_whitespace().nth(1)?.parse::<f64>().ok()
    }

    /// #feature PW-VOL — a volume change to a hardware endpoint must reach the
    /// session manager (which reads the device route), not just the node Props.
    /// Requires a live PipeWire session, so it is ignored by default:
    /// run with `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore = "requires a live PipeWire session"]
    fn test_live_device_route_sync() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (tx, rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let _handle = spawn(tx, cmd_rx);

        // Find the first hardware sink that reports a node volume.
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let mut sink: Option<(u32, String, f64)> = None;
        while std::time::Instant::now() < deadline {
            if let Ok(PwEvent::ObjectsUpdated { objects, .. }) =
                rx.recv_timeout(Duration::from_millis(500))
                && let Some(o) = objects
                    .iter()
                    .find(|o| {
                        o.object_type == PwObjectType::Sink && o.name.starts_with("alsa_output")
                    })
                    .and_then(|o| o.volume.map(|v| (o.id, o.name.clone(), v)))
            {
                sink = Some(o);
                break;
            }
        }
        let Some((id, name, node_volume)) = sink else {
            panic!("no hardware sink with a reported volume found");
        };

        let before = wpctl_volume(id).expect("wpctl get-volume works");
        // Pick a target clearly different from the session manager's value.
        let target = if before > 0.5 { 0.35 } else { 0.65 };
        // Let device `Route` subscriptions arrive before issuing the command.
        std::thread::sleep(Duration::from_millis(500));
        let _ = cmd_tx.send(PwCommand::Volume {
            target: name.clone(),
            volume: target,
        });

        let deadline = std::time::Instant::now() + Duration::from_millis(2000);
        let (mut node_seen, mut route_seen) = (false, false);
        while std::time::Instant::now() < deadline {
            if let Ok(PwEvent::ObjectsUpdated { objects, .. }) =
                rx.recv_timeout(Duration::from_millis(300))
                && let Some(o) = objects.iter().find(|o| o.id == id)
                && o.volume.is_some_and(|v| (v - target).abs() < 0.02)
            {
                node_seen = true;
            }
            if wpctl_volume(id).is_some_and(|v| (v - target).abs() < 0.02) {
                route_seen = true;
            }
            if node_seen && route_seen {
                break;
            }
        }

        // Restore the original audible volume before asserting.
        let _ = cmd_tx.send(PwCommand::Volume {
            target: name,
            volume: node_volume,
        });
        std::thread::sleep(Duration::from_millis(300));

        assert!(node_seen, "node Props volume not updated");
        assert!(
            route_seen,
            "device route not updated; the session manager never saw the change"
        );
    }

    /// #feature PW-VOL — end-to-end smoke test of the live node listeners:
    /// volume changes must be reported promptly (as events), not on a poll.
    /// Requires a live PipeWire session, so it is ignored by default:
    /// run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "requires a live PipeWire session"]
    fn test_live_volume_listener_smoke() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (tx, rx) = mpsc::channel();
        let (_cmd_tx, cmd_rx) = mpsc::channel();
        let _handle = spawn(tx, cmd_rx);

        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let mut before: Option<f64> = None;
        while std::time::Instant::now() < deadline {
            if let Ok(PwEvent::ObjectsUpdated { objects, .. }) =
                rx.recv_timeout(Duration::from_millis(500))
                && let Some(v) = objects
                    .iter()
                    .find(|o| o.id == 44 || o.name.contains("default-sink"))
                    .and_then(|o| o.volume)
            {
                before = Some(v);
                break;
            }
        }
        let Some(before) = before else {
            panic!("no volume reported for the default sink via listeners");
        };

        let target = (before + 0.05).min(1.0);
        let ok = std::process::Command::new("wpctl")
            .args(["set-volume", "44", &format!("{target:.3}")])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "wpctl set-volume failed");

        let deadline = std::time::Instant::now() + Duration::from_millis(2000);
        let mut updated = false;
        while std::time::Instant::now() < deadline {
            if let Ok(PwEvent::ObjectsUpdated { objects, .. }) =
                rx.recv_timeout(Duration::from_millis(300))
                && let Some(v) = objects
                    .iter()
                    .find(|o| o.id == 44 || o.name.contains("default-sink"))
                    .and_then(|o| o.volume)
                && (v - target).abs() < 0.02
            {
                updated = true;
                break;
            }
        }
        let _ = std::process::Command::new("wpctl")
            .args(["set-volume", "44", &format!("{before:.3}")])
            .status();
        assert!(updated, "volume change not reported within 2 s");
    }

    #[test]
    fn forwarder_drop_guard_sets_shutdown_flag_on_any_exit() {
        let flag = Arc::new(AtomicBool::new(false));
        {
            let _guard = ShutdownFlagOnDrop(Arc::clone(&flag));
        }
        assert!(flag.load(Ordering::Acquire));
    }
}
