//! "Run on: Auto" inside the worker child: the child asks the OS what the graphics cards offer,
//! runs `oxi_core::placement::place` and loads where it says. It is done here, not in the
//! daemon, because DXGI and the performance-counter library would stay in the daemon for life
//! (+3.6 MB private, measured 2026-12-10) and the child exits on unload, taking them along.

use std::path::{Path, PathBuf};

use oxi_core::config::Advanced;
use oxi_core::device::{Device, DeviceChoice};
use oxi_core::machine::EngineWarning;
use oxi_core::placement::{self, Gpu, Input, Placement, VideoMemory, Why};
use oxi_platform::video_memory;
use serde::{Deserialize, Serialize};

use crate::{Engine, Error, list_devices};

/// What the daemon alone knows, sent with a `Load` of "Auto": it is the child's cue to place the
/// model itself. Absent for a named device, the processor and a pinned fallback.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Placing {
    /// The compact file of the model, when it is on disk and verified.
    pub twin: Option<PathBuf>,
    /// Realtime factors learned in this daemon session for the configured model, by device name
    /// (`None` is the processor).
    pub speeds: Vec<(Option<String>, f32)>,
}

/// A model loaded by [`load`], and what the budget wait needs.
pub(crate) struct Placed {
    pub engine: Engine,
    pub watch: Option<WatchSpec>,
}

/// Where the budget wait looks and what it waits for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WatchSpec {
    /// The adapter's DXGI name, and its place among the adapters of that name.
    pub adapter: String,
    pub nth: usize,
    /// The card shares system memory: its dedicated slice is no measure of what is free.
    pub integrated: bool,
    /// Memory the loaded model needs while it sits on this card: the OS cutting the budget below
    /// it is an alarm.
    pub squeeze: Option<u64>,
    /// Memory the full model needs while it runs off the card for lack of memory: the card having
    /// room for it again is an alarm, once.
    pub room: Option<u64>,
}

/// What the budget wait tells the child's main loop.
pub(crate) enum Alarm {
    Low { budget: u64, need: u64 },
    Room { free: u64, need: u64 },
}

/// What [`decide`] answers: the rule's placement, for each card the DXGI adapter it was matched to
/// (its name and place among the adapters of that name), and the card Auto would use with room.
type Decision = (Placement, Vec<Option<(String, usize)>>, Option<usize>);

/// The rule's answer for these inputs; pure, so a table can test it.
fn decide(
    devices: &[Device],
    budgets: &[(String, VideoMemory)],
    size: u64,
    twin_size: Option<u64>,
    placing: &Placing,
) -> Decision {
    let speed_of = |name: Option<&str>| {
        placing
            .speeds
            .iter()
            .find(|(n, _)| n.as_deref() == name)
            .map(|(_, s)| *s)
    };
    // ggml and DXGI list cards of one name in the same relative order: the second of ggml's is the
    // second of DXGI's.
    let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
    let matched: Vec<Option<(usize, &(String, VideoMemory))>> = devices
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let nth = devices[..i]
                .iter()
                .filter(|e| same(&e.description, &d.description))
                .count();
            let found = placement::adapter_for(&d.description, nth, budgets)?;
            let at = budgets.iter().position(|b| std::ptr::eq(b, found))?;
            let place = budgets[..at]
                .iter()
                .filter(|b| same(&b.0, &found.0))
                .count();
            Some((place, found))
        })
        .collect();
    let adapters = matched
        .iter()
        .map(|m| m.map(|(place, (name, _))| (name.clone(), place)))
        .collect();
    let gpus: Vec<Gpu<'_>> = devices
        .iter()
        .zip(&matched)
        .map(|(device, m)| Gpu {
            device,
            memory: m.map(|(_, (_, memory))| VideoMemory {
                // An integrated card draws on system memory: its dedicated slice says nothing of
                // what it can take.
                adapter_free: memory.adapter_free.filter(|_| !device.uma),
                ..*memory
            }),
            speed: speed_of(Some(&device.name)),
        })
        .collect();
    let put = placement::place(&Input {
        gpus: &gpus,
        cpu_speed: speed_of(None),
        size,
        twin_size,
        choice: &DeviceChoice::Auto,
    });
    let home = placement::home(&gpus);
    (put, adapters, home)
}

/// What the budget wait should do for a model placed as `put`: watch for a squeeze while it sits
/// on a card whose budget the OS reported; watch for room while it runs off the card for lack of
/// memory (then the card is the one Auto would have used, `home`). `None` when there is no
/// adapter to watch or nothing to wait for.
fn watch_spec(
    devices: &[Device],
    adapters: &[Option<(String, usize)>],
    put: &Placement,
    on_card: bool,
    (loaded_need, full_need): (u64, u64),
    home: Option<usize>,
) -> Option<WatchSpec> {
    let off_for_memory = matches!(put.why, Why::Short { .. } | Why::Compact { .. });
    let card = put
        .device
        .filter(|_| on_card)
        .or(home.filter(|_| off_for_memory))?;
    let (adapter, nth) = adapters[card].clone()?;
    let squeeze = (put.device == Some(card) && on_card).then_some(loaded_need);
    let room = off_for_memory.then_some(full_need);
    (squeeze.is_some() || room.is_some()).then(|| WatchSpec {
        adapter,
        nth,
        integrated: devices[card].uma,
        squeeze,
        room,
    })
}

/// Loads `path`; with `placing` the model goes where [`placement::place`] says, else where
/// `choice` says. The reply's warning carries the rule's note when Auto did not take the usual
/// card (`EngineWarning::AutoPlaced`), and `LoadInfo::twin` says the compact file was loaded.
pub(crate) fn load(
    path: &Path,
    choice: &DeviceChoice,
    adv: &Advanced,
    placing: Option<&Placing>,
) -> Result<Placed, Error> {
    let Some(placing) = placing else {
        return Ok(Placed {
            engine: Engine::load_with(path, choice, adv)?,
            watch: None,
        });
    };
    // The OS read (DXGI, then a performance counter that takes 200 ms to start) overlaps the
    // ggml device scan, which starts the Vulkan loader.
    let budgets = std::thread::spawn(video_memory::budgets);
    let devices = list_devices();
    let budgets = budgets.join().unwrap_or_default();
    let size = std::fs::metadata(path).map_or(0, |m| m.len());
    let twin = placing.twin.as_deref().filter(|t| t.is_file());
    let twin_size = twin
        .and_then(|t| std::fs::metadata(t).ok())
        .map(|m| m.len());
    let (put, adapters, home) = decide(&devices, &budgets, size, twin_size, placing);
    let use_twin = put.twin.then_some(twin).flatten();
    let on = put.device.map(|i| &devices[i]);
    let target = on.map_or(DeviceChoice::Cpu, |d| DeviceChoice::Named(d.name.clone()));
    let file = use_twin.unwrap_or(path);
    let mut engine = Engine::load_with(file, &target, adv)?;
    let info = engine.info_mut();
    info.twin = use_twin.is_some();
    if info.warning.is_none()
        && let Some(reason) = put.note()
    {
        info.warning = Some(EngineWarning::AutoPlaced { reason });
    }
    let loaded = std::fs::metadata(file).map_or(size, |m| m.len());
    let watch = watch_spec(
        &devices,
        &adapters,
        &put,
        engine.info().device.is_some(),
        (placement::gpu_need(loaded), placement::gpu_need(size)),
        home,
    );
    Ok(Placed { engine, watch })
}

/// Starts the wait for the OS to change the memory of `spec`'s card, on a thread of its own: it
/// calls `alarm` with [`Alarm::Low`] when the budget falls below what the loaded model needs, and,
/// once, with [`Alarm::Room`] when the card has room for the full model again (read fresh, PDH and
/// all, so only on an event: nothing polls).
pub(crate) fn start_watch(
    spec: WatchSpec,
    alarm: impl Fn(Alarm) + Send + 'static,
) -> Option<video_memory::BudgetWatch> {
    let sent_room = std::sync::atomic::AtomicBool::new(false);
    let (adapter, nth) = (spec.adapter.clone(), spec.nth);
    video_memory::watch(&adapter, nth, move |now| {
        if let Some(need) = spec.squeeze
            && placement::budget_too_low(need, now.budget)
        {
            alarm(Alarm::Low {
                budget: now.budget,
                need,
            });
        }
        let Some(need) = spec.room else { return };
        if sent_room.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let fresh = video_memory::budgets()
            .into_iter()
            .filter(|(n, _)| *n == spec.adapter)
            .nth(spec.nth)
            .map(|(_, m)| VideoMemory {
                adapter_free: m.adapter_free.filter(|_| !spec.integrated),
                ..m
            });
        if let Some(memory) = fresh
            && placement::room_is_back(need, memory)
            && !sent_room.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            alarm(Alarm::Room {
                free: memory.free(),
                need,
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const TURBO: u64 = 1_624_555_275;

    fn card(name: &str, description: &str, uma: bool) -> Device {
        Device {
            name: name.into(),
            description: description.into(),
            uma,
        }
    }

    fn budgets(free: u64) -> Vec<(String, VideoMemory)> {
        vec![
            (
                "NVIDIA GeForce RTX 4070 SUPER".into(),
                VideoMemory {
                    budget: 11 * GIB,
                    used: 0,
                    adapter_free: Some(free),
                },
            ),
            (
                "AMD Radeon(TM) Graphics".into(),
                VideoMemory {
                    budget: 16 * GIB,
                    used: 0,
                    adapter_free: Some(0),
                },
            ),
        ]
    }

    fn devices() -> Vec<Device> {
        vec![
            card("Vulkan0", "NVIDIA GeForce RTX 4070 SUPER", false),
            card("Vulkan1", "AMD Radeon(TM) Graphics", true),
        ]
    }

    #[test]
    fn the_card_is_taken_while_it_has_room_and_a_game_sends_the_model_to_the_processor() {
        let none = Placing::default();
        let (put, names, _) = decide(&devices(), &budgets(9 * GIB), TURBO, None, &none);
        assert_eq!(put.device, Some(0));
        assert_eq!(
            names[0],
            Some(("NVIDIA GeForce RTX 4070 SUPER".to_owned(), 0))
        );
        // The discrete card is full of a game: the integrated one next to it is no fallback
        // (measured 2026-12-10 under a real squeeze: turbo took 37 s a clip on the AMD iGPU).
        let only_discrete = &devices()[..1];
        let (put, ..) = decide(&devices(), &budgets(GIB), TURBO, None, &none);
        assert_eq!(put.device, None);
        let (put, ..) = decide(only_discrete, &budgets(GIB), TURBO, None, &none);
        assert_eq!(put.device, None);
        assert!(put.note().unwrap().contains("1024 MiB free"));
        // Its compact file fits what is left.
        let (put, ..) = decide(
            only_discrete,
            &budgets(GIB),
            TURBO,
            Some(400_000_000),
            &none,
        );
        assert_eq!((put.device, put.twin), (Some(0), true));
    }

    #[test]
    fn speeds_from_the_daemon_are_matched_by_device_name() {
        let placing = Placing {
            twin: None,
            speeds: vec![(Some("Vulkan0".into()), 10.0), (None, 20.0)],
        };
        let (put, ..) = decide(&devices()[..1], &budgets(9 * GIB), TURBO, None, &placing);
        assert_eq!(put.device, None, "the processor measured twice as fast");
    }

    #[test]
    fn two_cards_of_one_name_each_get_their_own_adapter() {
        let twin_cards = vec![
            card("Vulkan0", "NVIDIA GeForce RTX 4070 SUPER", false),
            card("Vulkan1", "NVIDIA GeForce RTX 4070 SUPER", false),
        ];
        let adapter = |free| {
            (
                "NVIDIA GeForce RTX 4070 SUPER".to_owned(),
                VideoMemory {
                    budget: 11 * GIB,
                    used: 0,
                    adapter_free: Some(free),
                },
            )
        };
        // The first is full, the second is empty: the model goes to the second, and the watch of
        // it looks at the second adapter.
        let both = vec![adapter(GIB), adapter(9 * GIB)];
        let (put, names, _) = decide(&twin_cards, &both, TURBO, None, &Placing::default());
        assert_eq!(put.device, Some(1));
        assert_eq!(names[1].as_ref().map(|n| n.1), Some(1));
        // With only one adapter listed both map to it, as before.
        let (_, names, _) = decide(&twin_cards, &both[..1], TURBO, None, &Placing::default());
        assert_eq!(names[1].as_ref().map(|n| n.1), Some(0));
    }

    #[test]
    fn the_wait_squeezes_on_a_card_and_looks_for_room_off_it() {
        let cards = devices();
        let names = vec![Some(("NVIDIA GeForce RTX 4070 SUPER".to_owned(), 0)), None];
        let on_card = Placement {
            device: Some(0),
            twin: false,
            why: Why::Fits,
        };
        let spec =
            |put: &Placement, on, home| watch_spec(&cards, &names, put, on, (2_000, 3_000), home);
        let got = spec(&on_card, true, Some(0)).unwrap();
        assert_eq!((got.squeeze, got.room), (Some(2_000), None));
        // On the processor for lack of memory: wait for the card to have room for the full one.
        let off = Placement {
            device: None,
            twin: false,
            why: Why::Short {
                need: 3_000,
                free: 1,
            },
        };
        let got = spec(&off, false, Some(0)).unwrap();
        assert_eq!((got.squeeze, got.room), (None, Some(3_000)));
        // The compact file on the card: both, the squeeze of what is loaded, the room of the full.
        let compact = Placement {
            device: Some(0),
            twin: true,
            why: Why::Compact {
                need: 3_000,
                free: 1,
            },
        };
        let got = spec(&compact, true, Some(0)).unwrap();
        assert_eq!((got.squeeze, got.room), (Some(2_000), Some(3_000)));
        // Nothing to wait for: the processor by a measured speed, or a card the OS gave no
        // adapter for.
        let faster = Placement {
            device: None,
            twin: false,
            why: Why::CpuFaster,
        };
        assert_eq!(spec(&faster, false, Some(0)), None);
        assert_eq!(spec(&off, false, Some(1)), None);
    }
}
