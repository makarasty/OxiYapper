//! "Run on: Auto" inside the worker child: the child asks the OS what the graphics cards offer,
//! runs `oxi_core::placement::place` and loads where it says. It is done here, not in the
//! daemon, because DXGI and the performance-counter library would stay in the daemon for life
//! (+3.6 MB private, measured 2026-12-10) and the child exits on unload, taking them along.

use std::path::{Path, PathBuf};

use oxi_core::config::Advanced;
use oxi_core::device::{Device, DeviceChoice};
use oxi_core::machine::EngineWarning;
use oxi_core::placement::{self, Gpu, Input, Placement, VideoMemory};
use oxi_platform::video_memory::{self, Budgets};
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
    /// The adapter's DXGI name and the memory the loaded model needs, when it sits on a card whose
    /// budget the OS reported.
    pub watch: Option<(String, u64)>,
}

/// The rule's answer for these inputs; pure, so a table can test it.
fn decide(
    devices: &[Device],
    budgets: &Budgets,
    size: u64,
    twin_size: Option<u64>,
    placing: &Placing,
) -> (Placement, Vec<Option<String>>) {
    let speed_of = |name: Option<&str>| {
        placing
            .speeds
            .iter()
            .find(|(n, _)| n.as_deref() == name)
            .map(|(_, s)| *s)
    };
    let adapters: Vec<Option<String>> = devices
        .iter()
        .map(|d| placement::adapter_for(&d.description, budgets).map(|(n, _)| n.clone()))
        .collect();
    let gpus: Vec<Gpu<'_>> = devices
        .iter()
        .map(|device| Gpu {
            device,
            memory: placement::adapter_for(&device.description, budgets).map(|(_, m)| {
                VideoMemory {
                    // An integrated card draws on system memory: its dedicated slice says
                    // nothing of what it can take.
                    adapter_free: m.adapter_free.filter(|_| !device.uma),
                    ..*m
                }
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
    (put, adapters)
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
    let (put, adapters) = decide(&devices, &budgets, size, twin_size, placing);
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
    let watch = put
        .device
        .filter(|_| engine.info().device.is_some())
        .and_then(|i| {
            let loaded = std::fs::metadata(file).map_or(size, |m| m.len());
            Some((adapters[i].clone()?, placement::gpu_need(loaded)))
        });
    Ok(Placed { engine, watch })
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

    fn budgets(free: u64) -> Budgets {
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
        let (put, names) = decide(&devices(), &budgets(9 * GIB), TURBO, None, &none);
        assert_eq!(put.device, Some(0));
        assert_eq!(names[0].as_deref(), Some("NVIDIA GeForce RTX 4070 SUPER"));
        // The integrated card's own free memory is not read (its dedicated slice is no measure).
        let (put, _) = decide(&devices(), &budgets(GIB), TURBO, None, &none);
        assert_eq!(
            put.device,
            Some(1),
            "the integrated card still has the OS's offer"
        );
        let only_discrete = &devices()[..1];
        let (put, _) = decide(only_discrete, &budgets(GIB), TURBO, None, &none);
        assert_eq!(put.device, None);
        assert!(put.note().unwrap().contains("1024 MiB free"));
        // Its compact file fits what is left.
        let (put, _) = decide(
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
        let (put, _) = decide(&devices()[..1], &budgets(9 * GIB), TURBO, None, &placing);
        assert_eq!(put.device, None, "the processor measured twice as fast");
    }
}
