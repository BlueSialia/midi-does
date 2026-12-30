use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::task::{Context, Poll, Waker};

use iced::futures::stream::Stream;

use super::feedback::FeedbackOutput;
use crate::midi::MidiEvent;
use crate::pipewire::PwEvent;
use crate::tray::TrayMessage;

struct BridgeState<T> {
    queue: VecDeque<T>,
    closed: bool,
}

pub(super) struct BridgeShared<T> {
    state: Mutex<BridgeState<T>>,
    waker: Mutex<Option<Waker>>,
}

impl<T> BridgeShared<T> {
    fn new(closed: bool) -> Self {
        Self {
            state: Mutex::new(BridgeState {
                queue: VecDeque::new(),
                closed,
            }),
            waker: Mutex::new(None),
        }
    }
}

fn notify_waker<T>(shared: &BridgeShared<T>) {
    if let Some(w) = shared.waker.lock().unwrap().take() {
        w.wake();
    }
}

/// Stream adapter turning a blocking `std::sync::mpsc` channel into an Iced
/// subscription stream. Emits `Some(item)` per event, then `None` once on
/// channel disconnect so `App` can react (e.g. disable hide-to-tray), and ends.
pub(super) struct BridgeStream<T> {
    shared: Arc<BridgeShared<T>>,
    closed_emitted: bool,
}

impl<T> BridgeStream<T> {
    fn new(shared: Arc<BridgeShared<T>>) -> Self {
        Self {
            shared,
            closed_emitted: false,
        }
    }

    fn check_ready(&mut self) -> Poll<Option<Option<T>>> {
        let mut s = self.shared.state.lock().unwrap();
        if let Some(item) = s.queue.pop_front() {
            return Poll::Ready(Some(Some(item)));
        }
        if s.closed {
            if !self.closed_emitted {
                self.closed_emitted = true;
                return Poll::Ready(Some(None));
            }
            return Poll::Ready(None);
        }
        Poll::Pending
    }
}

impl<T> Stream for BridgeStream<T> {
    type Item = Option<T>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Poll::Ready(r) = self.check_ready() {
            return Poll::Ready(r);
        }

        *self.shared.waker.lock().unwrap() = Some(cx.waker().clone());

        // Re-check after registering the waker to close the lost-wakeup race.
        if let Poll::Ready(r) = self.check_ready() {
            return Poll::Ready(r);
        }
        Poll::Pending
    }
}

fn spawn_bridge<T: Send + 'static>(rx: mpsc::Receiver<T>) -> Arc<BridgeShared<T>> {
    let shared = Arc::new(BridgeShared::new(false));
    let shared_fwd = Arc::clone(&shared);
    // Detached forwarder thread: exits as soon as all channel senders drop,
    // and never joins from `App::drop` while MIDI callbacks still hold clones.
    std::thread::spawn(move || {
        while let Ok(item) = rx.recv() {
            shared_fwd.state.lock().unwrap().queue.push_back(item);
            notify_waker(&shared_fwd);
        }
        shared_fwd.state.lock().unwrap().closed = true;
        notify_waker(&shared_fwd);
    });
    shared
}

fn shared_from<T>(slot: &OnceLock<Arc<BridgeShared<T>>>) -> Arc<BridgeShared<T>> {
    slot.get()
        .cloned()
        .unwrap_or_else(|| Arc::new(BridgeShared::new(true)))
}

static MIDI_BRIDGE: OnceLock<Arc<BridgeShared<MidiEvent>>> = OnceLock::new();
static PW_BRIDGE: OnceLock<Arc<BridgeShared<PwEvent>>> = OnceLock::new();
static WORKER_BRIDGE: OnceLock<Arc<BridgeShared<FeedbackOutput>>> = OnceLock::new();
static TRAY_BRIDGE: OnceLock<Arc<BridgeShared<TrayMessage>>> = OnceLock::new();

pub(super) fn init_bridges(
    midi_rx: mpsc::Receiver<MidiEvent>,
    pw_rx: mpsc::Receiver<PwEvent>,
    worker_rx: mpsc::Receiver<FeedbackOutput>,
    tray_rx: mpsc::Receiver<TrayMessage>,
) {
    let _ = MIDI_BRIDGE.set(spawn_bridge(midi_rx));
    let _ = PW_BRIDGE.set(spawn_bridge(pw_rx));
    let _ = WORKER_BRIDGE.set(spawn_bridge(worker_rx));
    let _ = TRAY_BRIDGE.set(spawn_bridge(tray_rx));
}

pub(super) fn midi_stream() -> BridgeStream<MidiEvent> {
    BridgeStream::new(shared_from(&MIDI_BRIDGE))
}

pub(super) fn pw_stream() -> BridgeStream<PwEvent> {
    BridgeStream::new(shared_from(&PW_BRIDGE))
}

pub(super) fn worker_stream() -> BridgeStream<FeedbackOutput> {
    BridgeStream::new(shared_from(&WORKER_BRIDGE))
}

pub(super) fn tray_stream() -> BridgeStream<TrayMessage> {
    BridgeStream::new(shared_from(&TRAY_BRIDGE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn bridge_stream_delivers_items_then_disconnect_once_then_ends() {
        let (tx, rx) = mpsc::channel::<u32>();
        tx.send(10).unwrap();
        tx.send(20).unwrap();
        drop(tx);

        let shared = spawn_bridge(rx);
        let mut stream = BridgeStream::new(shared);
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);

        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match Pin::new(&mut stream).poll_next(&mut cx) {
                Poll::Ready(Some(Some(v))) => seen.push(Some(v)),
                Poll::Ready(Some(None)) => {
                    seen.push(None);
                    break;
                }
                Poll::Ready(None) | Poll::Pending => std::thread::yield_now(),
            }
        }
        assert_eq!(seen, vec![Some(10), Some(20), None]);
        assert_eq!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Ready(None),
            "stream terminates after emitting disconnect sentinel"
        );
    }
}
