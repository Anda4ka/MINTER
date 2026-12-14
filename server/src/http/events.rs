//! Server-sent events: the transport for the four desktop event channels.
//!
//! `app.js` listens for `mint-event`, `mint-first-confirm`, `mint-reauth` and
//! `batch-event`. Each frame is sent with `event:` set to that exact name, so
//! the shim's `listen(name, cb)` maps onto `EventSource.addEventListener` with
//! no client-side demultiplexing.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::{Stream, StreamExt};
use parking_lot::Mutex;
use serde_json::Value;
use tokio_stream::wrappers::BroadcastStream;

use crate::http::Ctx;

/// Frames retained for `Last-Event-ID` replay after a reconnect.
///
/// A mint builds its table incrementally, so a dropped connection that loses
/// the gap would leave rows missing until the run's final summary lands.
const REPLAY_BUFFER: usize = 512;

/// Slow-consumer allowance before the client is told it lagged.
const CHANNEL_CAPACITY: usize = 1024;

#[derive(Clone, Debug)]
pub struct Frame {
    pub seq: u64,
    pub event: String,
    pub payload: Value,
}

/// Identifies this process in every event id, so a `Last-Event-ID` minted by a
/// previous one can be recognised and discarded.
///
/// Not a secret and not persisted: uniqueness across restarts is the whole job.
fn boot_id() -> String {
    let mut buf = [0u8; 8];
    if getrandom::getrandom(&mut buf).is_err() {
        // Falling back to the clock keeps `Bus::new` infallible. Two boots
        // within the same nanosecond are not a case worth carrying a Result for.
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        buf = n.to_le_bytes();
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

pub struct Bus {
    tx: tokio::sync::broadcast::Sender<Frame>,
    seq: AtomicU64,
    recent: Mutex<VecDeque<Frame>>,
    /// Stamped into every event id — see [`Bus::resume_from`].
    boot: String,
}

impl Bus {
    pub fn new() -> Self {
        let (tx, _rx) = tokio::sync::broadcast::channel(CHANNEL_CAPACITY);
        Self {
            tx,
            seq: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::with_capacity(REPLAY_BUFFER)),
            boot: boot_id(),
        }
    }

    /// Resolve a `Last-Event-ID` header into "resume after this seq".
    ///
    /// `seq` is per-process and restarts at 0, but a browser's `EventSource`
    /// reconnects on its own and replays the id it last saw — which, after a
    /// server restart, was minted by the *previous* process and is numerically
    /// far ahead of the new counter. The live filter then dropped every frame
    /// until the new counter caught up: the page looked connected and received
    /// nothing, for as long as the old run had been.
    ///
    /// Ids therefore carry the boot id. An id from another boot is not a
    /// position we can honour, so it is treated as a fresh subscriber (0) —
    /// no replay, no filtering.
    fn resume_from(&self, raw: Option<&str>) -> u64 {
        let Some((boot, seq)) = raw.map(str::trim).and_then(|v| v.split_once('-')) else {
            return 0;
        };
        if boot != self.boot {
            return 0;
        }
        seq.parse::<u64>().unwrap_or(0)
    }

    pub fn publish(&self, event: &str, payload: Value) {
        let frame = Frame {
            seq: self.seq.fetch_add(1, Ordering::SeqCst) + 1,
            event: event.to_string(),
            payload,
        };
        {
            let mut recent = self.recent.lock();
            if recent.len() >= REPLAY_BUFFER {
                recent.pop_front();
            }
            recent.push_back(frame.clone());
        }
        // No subscribers is the normal case (nobody has the page open), so a
        // send error is not worth reporting.
        let _ = self.tx.send(frame);
    }

    /// Frames newer than `after`, oldest first. Empty when the gap is older
    /// than the buffer — the UI's final render is the backstop for that.
    fn replay_after(&self, after: u64) -> Vec<Frame> {
        self.recent
            .lock()
            .iter()
            .filter(|f| f.seq > after)
            .cloned()
            .collect()
    }
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

/// `id` is `<boot>-<seq>`, so a reconnect can be told apart from a restart.
fn to_sse(boot: &str, frame: &Frame) -> Event {
    Event::default()
        .id(format!("{boot}-{}", frame.seq))
        .event(&frame.event)
        .data(frame.payload.to_string())
}

/// `GET /api/events`
pub async fn stream(
    State(ctx): State<Arc<Ctx>>,
    headers: HeaderMap,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    // Subscribe BEFORE reading the replay buffer: a frame published in between
    // would otherwise fall in the gap between the two and be lost.
    let rx = ctx.bus.tx.subscribe();
    let after = ctx
        .bus
        .resume_from(headers.get("last-event-id").and_then(|v| v.to_str().ok()));
    let replayed = if after > 0 {
        ctx.bus.replay_after(after)
    } else {
        // A fresh subscriber sees only what happens from now on — exactly the
        // desktop's semantics, and what `app.js` is written against (it
        // subscribes before invoking, then renders authoritatively from the
        // command's return value).
        Vec::new()
    };
    let highest_replayed = replayed.last().map(|f| f.seq).unwrap_or(after);

    let boot = ctx.bus.boot.clone();
    let replay = futures_util::stream::iter(
        replayed
            .into_iter()
            .map(|f| Ok::<_, Infallible>(to_sse(&boot, &f)))
            .collect::<Vec<_>>(),
    );

    // Cloned per frame rather than moved: the closure is `FnMut`, so the inner
    // future cannot take ownership of a `String` captured by it.
    let live = BroadcastStream::new(rx).filter_map(move |res| {
        let boot = boot.clone();
        async move {
            match res {
                // Skip anything the replay already delivered, so a reconnect
                // does not show a row twice.
                Ok(f) if f.seq > highest_replayed => {
                    Some(Ok::<_, Infallible>(to_sse(&boot, &f)))
                }
                Ok(_) => None,
                // Lagged: the client fell behind the 1024-frame channel. Say so
                // rather than silently skipping — the UI's final render recovers.
                Err(_) => Some(Ok(Event::default()
                    .event("stream-lagged")
                    .data("{\"dropped\":true}"))),
            }
        }
    });

    Sse::new(replay.chain(live)).keep_alive(
        // A run can sit on a phase barrier for a long time, and a silent stream
        // invites the tunnel (or any proxy) to reap the connection.
        KeepAlive::new().interval(Duration::from_secs(15)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_last_event_id_from_a_previous_boot_is_ignored() {
        // Regression: `seq` restarts at 0 on every boot, but a browser's
        // EventSource reconnects on its own and replays the id it last saw.
        // After a restart that id came from the previous process and was far
        // ahead of the new counter, so the live filter dropped every frame —
        // the page stayed connected and received nothing until the new counter
        // caught up, which for a long run is longer than the run itself.
        let old = Bus::new();
        let new = Bus::new();
        assert_ne!(old.boot, new.boot, "each boot must be distinguishable");

        let stale = format!("{}-5000", old.boot);
        assert_eq!(
            new.resume_from(Some(&stale)),
            0,
            "an id from another boot is not a position we can honour"
        );
    }

    #[test]
    fn a_last_event_id_from_this_boot_resumes_where_it_left_off() {
        let bus = Bus::new();
        let id = format!("{}-42", bus.boot);
        assert_eq!(bus.resume_from(Some(&id)), 42);
        // Whitespace and absence are both "start fresh", never a panic.
        assert_eq!(bus.resume_from(Some(&format!("  {id}  "))), 42);
        assert_eq!(bus.resume_from(None), 0);
    }

    #[test]
    fn a_malformed_last_event_id_starts_fresh_instead_of_failing() {
        let bus = Bus::new();
        for raw in ["", "garbage", "1234", "-", &format!("{}-", bus.boot)] {
            assert_eq!(bus.resume_from(Some(raw)), 0, "raw={raw:?}");
        }
    }

    #[test]
    fn event_ids_carry_the_boot_so_a_restart_is_detectable() {
        let bus = Bus::new();
        bus.publish("mint-event", json!({}));
        let f = &bus.replay_after(0)[0];
        let id = format!("{}-{}", bus.boot, f.seq);
        // Round-trips through the same parser the stream uses.
        assert_eq!(bus.resume_from(Some(&id)), f.seq);
    }

    #[test]
    fn sequence_numbers_start_at_one_and_advance() {
        let bus = Bus::new();
        bus.publish("mint-event", json!({"n": 1}));
        bus.publish("mint-event", json!({"n": 2}));
        let all = bus.replay_after(0);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].seq, 1, "Last-Event-ID 0 must mean 'nothing seen yet'");
        assert_eq!(all[1].seq, 2);
    }

    #[test]
    fn replay_returns_only_frames_after_the_given_id() {
        let bus = Bus::new();
        for n in 0..5 {
            bus.publish("batch-event", json!({ "n": n }));
        }
        let tail = bus.replay_after(3);
        assert_eq!(tail.len(), 2, "frames 4 and 5");
        assert_eq!(tail[0].seq, 4);
        assert_eq!(tail[1].seq, 5);

        // Caught up: nothing to resend.
        assert!(bus.replay_after(5).is_empty());
    }

    #[test]
    fn the_replay_buffer_is_bounded_and_keeps_the_newest() {
        let bus = Bus::new();
        for n in 0..(REPLAY_BUFFER + 50) {
            bus.publish("mint-event", json!({ "n": n }));
        }
        let all = bus.replay_after(0);
        assert_eq!(all.len(), REPLAY_BUFFER, "buffer must not grow unbounded");
        // A reconnect older than the buffer gets whatever survives; the UI's
        // authoritative final render covers the rest.
        assert_eq!(all.last().unwrap().seq as usize, REPLAY_BUFFER + 50);
    }

    #[test]
    fn publishing_with_no_subscribers_is_not_an_error() {
        // The normal state: nobody has the page open. This must not panic or
        // drop the frame from the replay buffer.
        let bus = Bus::new();
        bus.publish("mint-event", json!({"address": "0xabc"}));
        assert_eq!(bus.replay_after(0).len(), 1);
    }

    #[tokio::test]
    async fn subscribers_receive_published_frames() {
        let bus = Bus::new();
        let mut rx = bus.tx.subscribe();
        bus.publish("mint-first-confirm", json!({"txHash": "0xdead"}));
        let got = rx.recv().await.unwrap();
        assert_eq!(got.event, "mint-first-confirm");
        assert_eq!(got.payload["txHash"], "0xdead");
    }

    #[test]
    fn frames_carry_the_desktop_channel_name_verbatim() {
        // `app.js` calls listen("mint-event"), listen("batch-event"), … so the
        // SSE `event:` field must match those names exactly.
        let bus = Bus::new();
        for name in [
            "mint-event",
            "mint-first-confirm",
            "mint-reauth",
            "batch-event",
        ] {
            bus.publish(name, json!({}));
        }
        let names: Vec<String> = bus.replay_after(0).into_iter().map(|f| f.event).collect();
        assert_eq!(
            names,
            vec![
                "mint-event",
                "mint-first-confirm",
                "mint-reauth",
                "batch-event"
            ]
        );
    }
}
