//! What a host may use. [`HostLimits::desktop`] is the default every desktop
//! and Android host runs with; [`HostLimits::phone_extension`] fits the iOS
//! packet tunnel, which iOS ends at 50 MiB.

use std::time::Duration;

use ratspeak_db::PoolConfig;
use ratspeak_ipc::MAX_FRAME_LEN;
use ratspeak_runtime::limits::{ActivityLimits, RuntimeLimits};

const MIB: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HostLimits {
    /// Tokio worker threads; `None` is one per core.
    pub worker_threads: Option<usize>,
    /// Tokio's blocking pool, where every database call runs; `None` is
    /// Tokio's default of 512.
    pub max_blocking_threads: Option<usize>,
    pub db_pool: PoolConfig,
    /// What one client may leave unread before the host drops it; it then
    /// reconnects and catches up from its cursor. At least one largest frame.
    pub client_byte_budget: usize,
    /// Events the replay ring keeps for reconnecting clients, and their
    /// payload bytes; older cursors resync instead.
    pub event_ring_capacity: usize,
    pub event_ring_bytes: usize,
    /// Live events held for a client still forwarding older ones; one that
    /// falls further behind resyncs.
    pub event_live_capacity: usize,
    /// The largest LXMF transfer in or out, in bytes, whatever the 1 MB
    /// setting says; `None` leaves it to the setting.
    pub transfer_limit_bytes: Option<usize>,
    /// Reticulum's duplicate-packet hashlist cap; `None` keeps upstream's
    /// 1,000,000.
    pub hashlist_maxsize: Option<usize>,
    /// Destinations Reticulum remembers at most; `None` keeps upstream's
    /// linger times alone. Contacts and destinations in use always stay.
    pub known_destinations_max: Option<usize>,
    /// How often the allocator's free pages go back to the system unasked;
    /// `None` keeps them for reuse until the system reports pressure.
    pub free_page_release: Option<Duration>,
    /// Passcodes are stretched by the app they were typed in, which has the
    /// memory; an app that cannot leaves it to the host.
    pub apps_stretch: bool,
    /// What an Activity capture holds in memory; it is never written down.
    pub activity: ActivityLimits,
}

impl HostLimits {
    /// The host as it always ran: sized by the machine, not by a budget.
    pub const fn desktop() -> Self {
        Self {
            worker_threads: None,
            max_blocking_threads: None,
            db_pool: PoolConfig::DEFAULT,
            client_byte_budget: 32 * MIB,
            event_ring_capacity: 4096,
            event_ring_bytes: 16 * MIB,
            event_live_capacity: 2048,
            transfer_limit_bytes: None,
            hashlist_maxsize: None,
            known_destinations_max: None,
            free_page_release: None,
            apps_stretch: false,
            // Android's recorder keeps its smaller mobile sizes.
            activity: ActivityLimits::PLATFORM,
        }
    }

    /// The offline host: storage alone, on two connections, whose stop
    /// drops nothing but the pool.
    pub const fn offline() -> Self {
        Self {
            worker_threads: Some(2),
            max_blocking_threads: Some(4),
            db_pool: PoolConfig {
                max_size: 2,
                min_idle: Some(1),
                idle_timeout: Some(Duration::from_secs(60)),
                cache_kib: Some(512),
            },
            ..Self::phone_extension()
        }
    }

    /// The host inside the iOS packet tunnel.
    pub const fn phone_extension() -> Self {
        Self {
            worker_threads: Some(2),
            max_blocking_threads: Some(8),
            db_pool: PoolConfig {
                max_size: 4,
                min_idle: Some(1),
                idle_timeout: Some(Duration::from_secs(60)),
                cache_kib: Some(512),
            },
            // One largest frame beside 2 MiB of other traffic.
            client_byte_budget: MAX_FRAME_LEN + 2 * MIB,
            event_ring_capacity: 512,
            event_ring_bytes: 2 * MIB,
            event_live_capacity: 256,
            transfer_limit_bytes: Some(ratspeak_runtime::state::LXMF_DELIVERY_LIMIT_1_MB_BYTES),
            // Generations rotate at half the cap on the transport's job tick
            // (2 s when throttled). 22,500 plus one tick of a 3,000 packet/s
            // flood stays under 28,672, what a 32,768-bucket set holds before
            // it doubles: two 1 MiB tables. Upstream's 1,000,000 grows one to
            // 16.5 MiB, and iOS killed its resize at 458,752 entries.
            hashlist_maxsize: Some(45_000),
            // Twice the never-used paths upstream keeps. Each costs a few KiB
            // across the host, and a busy network announces thousands within
            // the minutes upstream lets one linger.
            known_destinations_max: Some(3_000),
            // iOS counts freed pages the allocator keeps, and ends the tunnel at
            // its limit however little is in use: a burst of announces leaves
            // more free than used.
            free_page_release: Some(Duration::from_secs(10)),
            // 19 MiB for a phone's own, beside a network that can hold 35.
            apps_stretch: true,
            // Half of Android's ring, whose 1,000 slots take about a quarter
            // of the MiB up front; a quarter of its queue (about 38 KiB, held
            // capture or not); a short pseudonym per retained event, as
            // Android's 2,048 for 2,000.
            activity: ActivityLimits {
                ring_events: 1_000,
                ring_bytes: MIB,
                ingress_capacity: 256,
                tracked_pseudonyms: 1_024,
            },
        }
    }

    /// The multi-thread runtime a host with these limits runs on. With
    /// [`Self::desktop`] it is `tokio::runtime::Runtime::new()`.
    pub fn runtime(&self) -> std::io::Result<tokio::runtime::Runtime> {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.enable_all();
        if let Some(workers) = self.worker_threads {
            builder.worker_threads(workers);
        }
        if let Some(blocking) = self.max_blocking_threads {
            builder.max_blocking_threads(blocking);
        }
        builder.build()
    }

    pub(crate) fn runtime_limits(&self) -> RuntimeLimits {
        RuntimeLimits {
            transfer_limit_bytes: self.transfer_limit_bytes,
            hashlist_maxsize: self.hashlist_maxsize,
            known_destinations_max: self.known_destinations_max,
            activity: self.activity,
            profile: Default::default(),
        }
    }
}

impl Default for HostLimits {
    fn default() -> Self {
        Self::desktop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_keeps_what_hosts_always_had() {
        let desktop = HostLimits::desktop();
        assert_eq!(desktop.db_pool, PoolConfig::default());
        assert_eq!(desktop.runtime_limits(), RuntimeLimits::default());
        assert_eq!(
            (desktop.worker_threads, desktop.max_blocking_threads),
            (None, None)
        );
    }

    #[test]
    fn a_phone_pool_keeps_four_small_connections() {
        let pool = HostLimits::phone_extension().db_pool;
        assert_eq!(
            (pool.max_size, pool.min_idle, pool.cache_kib),
            (4, Some(1), Some(512))
        );
    }

    #[test]
    fn a_phone_client_budget_still_fits_the_largest_frame() {
        let phone = HostLimits::phone_extension();
        assert!(phone.client_byte_budget > MAX_FRAME_LEN);
        assert!(phone.client_byte_budget < HostLimits::desktop().client_byte_budget);
    }

    #[test]
    fn a_phone_activity_capture_is_sized_for_the_tunnel() {
        let activity = HostLimits::phone_extension().runtime_limits().activity;
        assert_eq!(
            activity,
            ActivityLimits {
                ring_events: 1_000,
                ring_bytes: MIB,
                ingress_capacity: 256,
                tracked_pseudonyms: 1_024,
            }
        );
        assert_eq!(
            HostLimits::desktop().runtime_limits().activity,
            if cfg!(target_os = "android") {
                ActivityLimits::MOBILE
            } else {
                ActivityLimits::DESKTOP
            }
        );
    }

    #[test]
    fn a_phone_runtime_has_the_workers_it_asks_for() {
        let runtime = HostLimits::phone_extension().runtime().unwrap();
        assert_eq!(runtime.metrics().num_workers(), 2);
    }

    mod phone_activity {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Condvar, Mutex};
        use std::time::Duration;

        use ratspeak_runtime::activity::producer::{
            self, DeliveryFailureReason, DestinationHash, LxmfDeliveryFailed, MessageId,
        };
        use ratspeak_runtime::activity::{
            ActivityBatchSink, ActivityBatchV1, ActivityPublishError, ActivityRecordOutcome,
            ActivityRecorder, ActivityReplayResultV1, CorrelationId,
        };

        use super::super::HostLimits;

        /// While `hold` is set, keeps the recorder's worker in its next
        /// publish until released.
        #[derive(Default)]
        struct HeldSink {
            hold: AtomicBool,
            held: AtomicBool,
            released: Mutex<bool>,
            wake: Condvar,
        }

        impl HeldSink {
            fn release(&self) {
                *self.released.lock().unwrap() = true;
                self.wake.notify_all();
            }
        }

        impl ActivityBatchSink for HeldSink {
            fn try_publish(&self, _batch: &ActivityBatchV1) -> Result<(), ActivityPublishError> {
                if self.hold.load(Ordering::Acquire) {
                    self.held.store(true, Ordering::Release);
                    let mut released = self.released.lock().unwrap();
                    while !*released {
                        released = self.wake.wait(released).unwrap();
                    }
                }
                Ok(())
            }
        }

        fn phone_recorder(sink: Arc<HeldSink>) -> ActivityRecorder {
            ActivityRecorder::with_limits(
                sink,
                HostLimits::phone_extension().runtime_limits().activity,
            )
        }

        /// A failed delivery: an error, so no rate limit, with two values to name.
        fn failed(n: u32) -> producer::ProducerEvent {
            let mut message = [0; 32];
            message[..4].copy_from_slice(&n.to_be_bytes());
            let mut destination = [0; 16];
            destination[..4].copy_from_slice(&n.to_be_bytes());
            producer::lxmf_delivery_failed(LxmfDeliveryFailed {
                message: MessageId::new(message),
                destination: DestinationHash::new(destination),
                link: None,
                reason: DeliveryFailureReason::LinkClosed,
                correlation_id: CorrelationId::random(),
            })
        }

        async fn wait_until(mut done: impl FnMut() -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !done() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("the worker catches up");
        }

        /// Records events `1..=count` (sequences 2 on, after the start
        /// marker) without ever filling the queue.
        async fn record(recorder: &ActivityRecorder, count: u32) {
            for n in 1..=count {
                let outcome = recorder.record_event(|| Ok(failed(n)));
                assert_eq!(outcome, ActivityRecordOutcome::Accepted, "{n}");
                if n % 128 == 0 || n == count {
                    let sequence = u64::from(n) + 1;
                    wait_until(|| recorder.status().latest() >= Some(sequence)).await;
                }
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_phone_capture_keeps_its_newest_thousand_events() {
            let recorder = phone_recorder(Arc::default());
            recorder.start().await.unwrap();
            record(&recorder, 1_200).await;
            let status = recorder.status();
            // Evictions add their own markers, so count what the ring holds.
            let held = status.latest().unwrap() - status.oldest().unwrap() + 1;
            assert_eq!(held, 1_000, "{:?}..{:?}", status.oldest(), status.latest());
            recorder.shutdown().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_phone_capture_names_its_first_1024_values_briefly() {
            let recorder = phone_recorder(Arc::default());
            let session = recorder.start().await.unwrap();
            let session = session.capture_session().unwrap().to_string();
            record(&recorder, 513).await;
            let ActivityReplayResultV1::Page { page } = recorder
                .replay(session, Some(512), 2, 64 * 1024)
                .await
                .unwrap()
            else {
                panic!("the capture replays");
            };
            let events = serde_json::to_value(page.events()).unwrap();
            let destination = |event: &serde_json::Value| {
                let attribute = event["attributes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|attribute| attribute["key"] == "destination")
                    .unwrap()
                    .clone();
                attribute["value"]["value"].clone()
            };
            // Event 512 takes the 1,024th entry; 513's values get full digests.
            let last_named = destination(&events[0]);
            assert_eq!(last_named["ordinal"], 512);
            assert_eq!(last_named["pseudonym"].as_str().unwrap().len(), 24);
            let unnamed = destination(&events[1]);
            assert!(unnamed.get("ordinal").is_none(), "{unnamed}");
            assert_eq!(unnamed["pseudonym"].as_str().unwrap().len(), 64);
            recorder.shutdown().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_phone_capture_queues_256_events_behind_a_busy_worker() {
            let sink = Arc::new(HeldSink {
                hold: AtomicBool::new(true),
                ..HeldSink::default()
            });
            let recorder = phone_recorder(Arc::clone(&sink));
            recorder.start().await.unwrap();
            // The start marker's batch holds the worker with nothing queued.
            wait_until(|| sink.held.load(Ordering::Acquire)).await;
            let mut queued = 0;
            let refused = loop {
                match recorder.record_event(|| Ok(failed(queued + 1))) {
                    ActivityRecordOutcome::Accepted => queued += 1,
                    other => break other,
                }
                assert!(queued <= 1_024, "the queue never fills");
            };
            assert_eq!(refused, ActivityRecordOutcome::IngressFull);
            assert_eq!(queued, 256);
            sink.release();
            recorder.shutdown().await.unwrap();
        }
    }
}
