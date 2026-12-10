//! Where "Run on: Auto" puts the model (round 7, R7.2): a graphics card when the model fits the
//! memory the OS lets this app use on it, else its compact file on the card, else the processor.
//! Pure: the daemon reads the OS numbers and hands them in.
//!
//! The need is a factor of the file size. Measured 2026-11-30 on Vulkan (R6.2), loaded and idle:
//! turbo f16, a 1.62 GB file, 1.8 GiB (1.19 times the file); podlodka f16, 3.10 GB, 3.5 GiB
//! (1.21 times). Both are weights plus the KV cache and compute buffers of the same
//! architecture, so the factor is 6/5, and [`MARGIN`] covers what moves under it (a driver, a
//! game's own allocations). A quantized file keeps the same activation buffers, so its factor
//! is a little low; the margin is bigger than that gap for the registry's compact files.

use crate::device::{Device, DeviceChoice, pick};

const MIB: u64 = 1 << 20;
/// Left free beyond the model's need.
pub const MARGIN: u64 = 512 * MIB;
/// How much faster the processor must measure than the card before Auto prefers it.
const CPU_WINS_BY: f32 = 1.1;

/// What the model needs of graphics memory, from its file size (see the module note).
#[must_use]
pub const fn gpu_need(file_size: u64) -> u64 {
    file_size.saturating_add(file_size / 5)
}

/// Graphics memory the OS offers this app on one adapter, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoMemory {
    /// What the OS says the app may use now; it falls when another program takes memory.
    pub budget: u64,
    /// What the asking process already uses of it.
    pub used: u64,
    /// What no process of the machine holds on the card (its dedicated memory less the system-wide
    /// usage). The budget is the OS's target for this process and does not shrink for other
    /// processes' plain use (2026-12-10: 11.0 GiB of 12 while others held 4), so a game that fills
    /// the card shows only here. `None` when the counters are unreadable or the card shares
    /// system memory.
    pub adapter_free: Option<u64>,
}

impl VideoMemory {
    /// What a new model can take: the smaller of what the OS offers this process and what the
    /// card has free.
    #[must_use]
    pub const fn free(self) -> u64 {
        let own = self.budget.saturating_sub(self.used);
        match self.adapter_free {
            Some(card) if card < own => card,
            _ => own,
        }
    }
}

/// Whether a model of `need` bytes fits `memory` with the margin.
#[must_use]
pub const fn fits(need: u64, memory: VideoMemory) -> bool {
    memory.free() >= need.saturating_add(MARGIN)
}

/// Whether a budget has fallen too low for a model of `need` bytes that is loaded: the model's
/// own memory is part of the budget, so no `used` is subtracted.
#[must_use]
pub const fn budget_too_low(need: u64, budget: u64) -> bool {
    budget < need.saturating_add(MARGIN)
}

/// More than the budget the model needs and its margin, before a model that runs off its card for
/// lack of memory is asked to come back: a card that just fits would fill again with the next
/// allocation of the program that freed it.
const ROOM_EXTRA: u64 = 512 * MIB;

/// Whether the card has room for a model of `need` bytes that now runs elsewhere, with the margin
/// of [`fits`] and [`ROOM_EXTRA`] on top, so a reload does not flap.
#[must_use]
pub const fn room_is_back(need: u64, memory: VideoMemory) -> bool {
    memory.free() >= need.saturating_add(MARGIN).saturating_add(ROOM_EXTRA)
}

/// The OS adapter that is ggml's card `description`, the `nth` of those with that name (case
/// aside; ggml and DXGI list equal cards in the same relative order, and neither gives the other's
/// id), else the only adapter there is. Two adapters and no name match is `None`: no figure rather
/// than one read off the wrong card (same rule as `models::graphics_memory`).
#[must_use]
pub fn adapter_for<'a, T>(
    description: &str,
    nth: usize,
    adapters: &'a [(String, T)],
) -> Option<&'a (String, T)> {
    let name = description.trim();
    adapters
        .iter()
        .filter(|(n, _)| !name.is_empty() && n.trim().eq_ignore_ascii_case(name))
        .nth(nth)
        .or(match adapters {
            [only] => Some(only),
            _ => None,
        })
}

/// The card Auto would use if it had room: the first of its candidates (see [`place`]).
#[must_use]
pub fn home(gpus: &[Gpu<'_>]) -> Option<usize> {
    order(gpus).first().copied()
}

/// One graphics card and what is known of it now.
#[derive(Debug, Clone)]
pub struct Gpu<'a> {
    pub device: &'a Device,
    /// `None` when the OS did not say: Auto then trusts the card, as before this rule.
    pub memory: Option<VideoMemory>,
    /// Measured realtime factor on this card for this model (audio seconds per second spent);
    /// higher is faster.
    pub speed: Option<f32>,
}

/// What the rule looks at.
#[derive(Debug, Clone)]
pub struct Input<'a> {
    /// The cards in ggml's order.
    pub gpus: &'a [Gpu<'a>],
    /// The processor's measured realtime factor for this model.
    pub cpu_speed: Option<f32>,
    /// Size of the model file.
    pub size: u64,
    /// Size of its compact file when that one is on disk.
    pub twin_size: Option<u64>,
    /// "Run on".
    pub choice: &'a DeviceChoice,
}

/// Why the rule put the model where it did.
#[derive(Debug, Clone, PartialEq)]
pub enum Why {
    /// The person named the device: honoured whatever it has free.
    Pinned,
    /// ggml lists no card.
    NoGpu,
    /// The card has room.
    Fits,
    /// The OS did not say how much memory the card has: the card is tried, as before.
    Unknown,
    /// Both fit and the measured speed says the processor is the faster.
    CpuFaster,
    /// Both fit and the measured speed picked this card over another.
    GpuFaster,
    /// The full file does not fit the card; its compact file does.
    Compact { need: u64, free: u64 },
    /// No card has room for the model.
    Short { need: u64, free: u64 },
}

/// The rule's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    /// Index in the card list; `None` is the processor.
    pub device: Option<usize>,
    /// The compact file is the one to load.
    pub twin: bool,
    pub why: Why,
}

fn mib(bytes: u64) -> String {
    format!("{} MiB", bytes >> 20)
}

impl Placement {
    /// A line for the log and the settings window when Auto did something the person would not
    /// guess (the processor, the compact file); `None` for the usual card.
    #[must_use]
    pub fn note(&self) -> Option<String> {
        match &self.why {
            Why::Short { need, free } => Some(format!(
                "graphics memory is short ({} free, the model needs {}): running on the processor",
                mib(*free),
                mib(need.saturating_add(MARGIN))
            )),
            Why::Compact { need, free } => Some(format!(
                "graphics memory is short ({} free): running the compact file on the graphics card, \
                 the full one needs {}",
                mib(*free),
                mib(need.saturating_add(MARGIN))
            )),
            Why::CpuFaster => Some("the processor measured faster than the graphics card".into()),
            Why::Pinned | Why::NoGpu | Why::Fits | Why::Unknown | Why::GpuFaster => None,
        }
    }
}

/// The cards Auto may use, in ggml's order: the discrete ones, or the integrated ones when there
/// is no discrete card (as `device::pick` always did). With a discrete card full, an integrated one
/// is not a fallback: measured 2026-12-10, an AMD iGPU took 37 s per dictation clip of turbo where
/// the RTX 4070 SUPER takes 0.4 s, and it draws on the RAM the owner wants spared.
fn order(gpus: &[Gpu<'_>]) -> Vec<usize> {
    let discrete: Vec<usize> = (0..gpus.len()).filter(|&i| !gpus[i].device.uma).collect();
    if discrete.is_empty() {
        (0..gpus.len()).collect()
    } else {
        discrete
    }
}

/// Where the model goes. A named device or the processor is the person's choice and stands
/// (`pick` resolves a name that is gone to Auto's old pick, as before). Auto goes to the first
/// card with room, or the card measured fastest when several have; the processor only when it
/// was measured faster than the card that has room, or no card has room.
#[must_use]
pub fn place(input: &Input<'_>) -> Placement {
    let devices: Vec<Device> = input.gpus.iter().map(|g| g.device.clone()).collect();
    if *input.choice != DeviceChoice::Auto {
        return Placement {
            device: pick(&devices, input.choice).index,
            twin: false,
            why: Why::Pinned,
        };
    }
    let ranked = order(input.gpus);
    if ranked.is_empty() {
        return Placement {
            device: None,
            twin: false,
            why: Why::NoGpu,
        };
    }
    let need = gpu_need(input.size);
    let room = |i: usize, need: u64| input.gpus[i].memory.is_none_or(|m| fits(need, m));
    let roomy: Vec<usize> = ranked.iter().copied().filter(|&i| room(i, need)).collect();
    if let Some(&first) = roomy.first() {
        let faster = roomy
            .iter()
            .copied()
            .filter(|&i| input.gpus[i].speed.is_some())
            .max_by(|&a, &b| {
                input.gpus[a]
                    .speed
                    .partial_cmp(&input.gpus[b].speed)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        let best = faster.unwrap_or(first);
        if let (Some(cpu), Some(gpu)) = (input.cpu_speed, input.gpus[best].speed)
            && cpu > gpu * CPU_WINS_BY
        {
            return Placement {
                device: None,
                twin: false,
                why: Why::CpuFaster,
            };
        }
        let why = match (input.gpus[best].memory, faster) {
            (None, _) => Why::Unknown,
            (Some(_), Some(f)) if f != first => Why::GpuFaster,
            _ => Why::Fits,
        };
        return Placement {
            device: Some(best),
            twin: false,
            why,
        };
    }
    let most_free = ranked
        .iter()
        .filter_map(|&i| input.gpus[i].memory.map(VideoMemory::free))
        .max()
        .unwrap_or(0);
    if let Some(twin) = input.twin_size {
        let small = gpu_need(twin);
        if let Some(&i) = ranked.iter().find(|&&i| room(i, small)) {
            return Placement {
                device: Some(i),
                twin: true,
                why: Why::Compact {
                    need,
                    free: most_free,
                },
            };
        }
    }
    Placement {
        device: None,
        twin: false,
        why: Why::Short {
            need,
            free: most_free,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const TURBO: u64 = 1_624_555_275;
    const LARGE: u64 = 3_095_033_483;
    const TURBO_Q5: u64 = 573_000_000;

    fn dev(name: &str, uma: bool) -> Device {
        Device {
            name: name.into(),
            description: String::new(),
            uma,
        }
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "the tables are lists of the rule's Option input"
    )]
    fn free(gib_tenths: u64) -> Option<VideoMemory> {
        Some(VideoMemory {
            budget: gib_tenths * GIB / 10,
            used: 0,
            adapter_free: None,
        })
    }

    fn run(
        devices: &[Device],
        memory: &[Option<VideoMemory>],
        speeds: &[Option<f32>],
        cpu_speed: Option<f32>,
        size: u64,
        twin_size: Option<u64>,
        choice: &DeviceChoice,
    ) -> Placement {
        let gpus: Vec<Gpu<'_>> = devices
            .iter()
            .enumerate()
            .map(|(i, device)| Gpu {
                device,
                memory: memory[i],
                speed: speeds.get(i).copied().flatten(),
            })
            .collect();
        place(&Input {
            gpus: &gpus,
            cpu_speed,
            size,
            twin_size,
            choice,
        })
    }

    fn one(memory: Option<VideoMemory>, size: u64, twin: Option<u64>) -> Placement {
        run(
            &[dev("Vulkan0", false)],
            &[memory],
            &[],
            None,
            size,
            twin,
            &DeviceChoice::Auto,
        )
    }

    #[test]
    #[allow(
        clippy::cast_precision_loss,
        reason = "byte counts of a few GB in a ratio"
    )]
    fn the_need_follows_the_two_measured_models() {
        // 1.8 and 3.5 GiB measured; the factor stays within 5 % of both.
        let near = |got: u64, measured_gib: f64| {
            let measured = measured_gib * f64::from(1u32 << 30);
            ((got as f64) / measured - 1.0).abs() < 0.05
        };
        assert!(near(gpu_need(TURBO), 1.8), "{}", gpu_need(TURBO));
        assert!(near(gpu_need(LARGE), 3.5), "{}", gpu_need(LARGE));
    }

    #[test]
    fn the_table() {
        // The card has room: GPU, no note.
        let got = one(free(110), TURBO, None);
        assert_eq!(
            (got.device, got.twin, &got.why),
            (Some(0), false, &Why::Fits)
        );
        assert_eq!(got.note(), None);

        // The big model on a card with 3 GiB free: does not fit, no twin on disk: processor.
        let got = one(free(30), LARGE, None);
        assert_eq!((got.device, got.twin), (None, false));
        assert!(matches!(got.why, Why::Short { .. }));
        let note = got.note().unwrap();
        assert!(
            note.contains("3072 MiB free")
                && note.contains("needs 4053 MiB")
                && note.contains("processor"),
            "{note}"
        );

        // The same with its compact file on disk: the card, the compact file.
        let got = one(free(30), LARGE, Some(TURBO_Q5));
        assert_eq!((got.device, got.twin), (Some(0), true));
        assert!(matches!(got.why, Why::Compact { .. }));
        assert!(got.note().unwrap().contains("compact"));

        // A twin that does not fit either: the processor.
        let got = one(free(5), LARGE, Some(LARGE));
        assert_eq!((got.device, got.twin), (None, false));

        // The budget says nothing: the card is trusted, as before.
        let got = one(None, LARGE, None);
        assert_eq!((got.device, &got.why), (Some(0), &Why::Unknown));
        assert_eq!(got.note(), None);

        // Memory the app already holds does not count as free.
        let used = Some(VideoMemory {
            budget: 4 * GIB,
            used: 3 * GIB,
            adapter_free: None,
        });
        assert_eq!(one(used, TURBO, None).device, None);

        // The edge: exactly need + margin fits, one byte less does not.
        let edge = |extra: i64| {
            let m = VideoMemory {
                budget: (gpu_need(TURBO) + MARGIN)
                    .checked_add_signed(extra)
                    .unwrap(),
                used: 0,
                adapter_free: None,
            };
            one(Some(m), TURBO, None).device
        };
        assert_eq!(edge(0), Some(0));
        assert_eq!(edge(-1), None);
    }

    #[test]
    fn a_pinned_device_is_honoured_even_with_no_room() {
        let devices = [dev("Vulkan0", false), dev("Vulkan1", true)];
        let memory = [free(5), free(5)];
        let go = |choice: &DeviceChoice| {
            run(&devices, &memory, &[], None, LARGE, Some(TURBO_Q5), choice)
        };
        let got = go(&DeviceChoice::Named("Vulkan1".into()));
        assert_eq!(
            (got.device, got.twin, &got.why),
            (Some(1), false, &Why::Pinned)
        );
        let got = go(&DeviceChoice::Cpu);
        assert_eq!(
            (got.device, got.twin, &got.why),
            (None, false, &Why::Pinned)
        );
        // A named card that is gone resolves as `pick` does (Auto's old order).
        let got = go(&DeviceChoice::Named("Gone".into()));
        assert_eq!(got.device, Some(0));
        assert_eq!(got.note(), None);
    }

    #[test]
    fn no_card_listed_is_the_processor_with_nothing_to_say() {
        let got = run(&[], &[], &[], None, TURBO, None, &DeviceChoice::Auto);
        assert_eq!((got.device, &got.why), (None, &Why::NoGpu));
        assert_eq!(got.note(), None);
    }

    #[test]
    fn an_integrated_card_is_used_only_when_there_is_no_discrete_one() {
        let both = [dev("Vulkan0", true), dev("Vulkan1", false)];
        let auto = |m: [Option<VideoMemory>; 2]| {
            run(&both, &m, &[], None, TURBO, None, &DeviceChoice::Auto).device
        };
        assert_eq!(auto([free(80), free(80)]), Some(1), "discrete first");
        // The discrete card is full: the integrated one is no fallback (37 s a clip measured).
        assert_eq!(auto([free(80), free(10)]), None);
        let alone = run(
            &both[..1],
            &[free(80)],
            &[],
            None,
            TURBO,
            None,
            &DeviceChoice::Auto,
        );
        assert_eq!(alone.device, Some(0));
    }

    #[test]
    fn measured_speed_picks_among_the_devices_that_fit() {
        let devices = [dev("Vulkan0", false), dev("Vulkan1", false)];
        let both = [free(110), free(110)];
        let go = |speeds: &[Option<f32>], cpu: Option<f32>| {
            run(
                &devices,
                &both,
                speeds,
                cpu,
                TURBO,
                None,
                &DeviceChoice::Auto,
            )
        };
        // Nothing measured: the card first.
        assert_eq!(go(&[], None).device, Some(0));
        // The processor is not measured, the card is: the card.
        assert_eq!(go(&[Some(20.0)], None).device, Some(0));
        // The second card measured faster than the first.
        let got = go(&[Some(10.0), Some(12.0)], None);
        assert_eq!((got.device, &got.why), (Some(1), &Why::GpuFaster));
        // The processor measured clearly faster than the best card.
        let got = go(&[Some(10.0)], Some(15.0));
        assert_eq!((got.device, &got.why), (None, &Why::CpuFaster));
        assert!(got.note().unwrap().contains("faster"));
        // Within 10 %: the card stays.
        assert_eq!(go(&[Some(10.0)], Some(10.5)).device, Some(0));
        // The processor faster, but the card has no measure: the card is tried first.
        assert_eq!(go(&[], Some(15.0)).device, Some(0));
    }

    #[test]
    fn another_process_holding_the_card_sends_the_model_to_the_processor_or_its_compact_file() {
        // The OS still offers this process 11 GiB, but a game holds all but 2 GiB of the card.
        let held = VideoMemory {
            budget: 11 * GIB,
            used: 0,
            adapter_free: Some(2 * GIB),
        };
        assert_eq!(held.free(), 2 * GIB);
        let got = one(Some(held), TURBO, None);
        assert_eq!((got.device, got.twin), (None, false));
        let note = got.note().unwrap();
        assert!(
            note.contains("2048 MiB free") && note.contains("needs 2371 MiB"),
            "{note}"
        );
        // Its compact file (about 1.2e9 bytes with the margin) still fits in what is left.
        let got = one(Some(held), TURBO, Some(TURBO_Q5));
        assert_eq!((got.device, got.twin), (Some(0), true));
        // The card is empty again: a free card does not lower the OS's own offer.
        let roomy = VideoMemory {
            adapter_free: Some(12 * GIB),
            ..held
        };
        assert_eq!(one(Some(roomy), TURBO, None).device, Some(0));
        let squeezed_by_the_os = VideoMemory {
            budget: GIB,
            ..roomy
        };
        assert_eq!(one(Some(squeezed_by_the_os), TURBO, None).device, None);
    }

    #[test]
    fn a_card_without_room_is_not_picked_for_its_speed() {
        let devices = [dev("Vulkan0", false), dev("Vulkan1", false)];
        let got = run(
            &devices,
            &[free(10), free(110)],
            &[Some(30.0), Some(5.0)],
            None,
            TURBO,
            None,
            &DeviceChoice::Auto,
        );
        assert_eq!(got.device, Some(1));
    }

    #[test]
    fn a_card_finds_its_adapter_by_name_or_as_the_only_one() {
        let two = [
            ("NVIDIA GeForce RTX 4070 SUPER".to_owned(), 1),
            ("AMD Radeon(TM) Graphics".to_owned(), 2),
        ];
        let found = |d: &str, nth: usize, list: &[(String, i32)]| {
            adapter_for(d, nth, list).map(|(_, v)| *v)
        };
        assert_eq!(found(" nvidia geforce rtx 4070 super", 0, &two), Some(1));
        assert_eq!(found("Vulkan0", 0, &two), None);
        assert_eq!(found("", 0, &two), None);
        assert_eq!(found("Vulkan0", 0, &two[..1]), Some(1));
        assert_eq!(found("Vulkan0", 0, &[]), None);
        // Two cards of one name: the second of ggml's is the second of DXGI's.
        let twins = [
            ("NVIDIA GeForce RTX 4070 SUPER".to_owned(), 1),
            ("NVIDIA GeForce RTX 4070 SUPER".to_owned(), 2),
        ];
        assert_eq!(found("NVIDIA GeForce RTX 4070 SUPER", 0, &twins), Some(1));
        assert_eq!(found("NVIDIA GeForce RTX 4070 SUPER", 1, &twins), Some(2));
        assert_eq!(found("NVIDIA GeForce RTX 4070 SUPER", 2, &twins), None);
    }

    #[test]
    fn a_model_off_its_card_is_asked_back_only_with_room_to_spare() {
        let need = gpu_need(TURBO);
        let with = |free| VideoMemory {
            budget: 11 * GIB,
            used: 0,
            adapter_free: Some(free),
        };
        // Enough to load (need + margin) is not enough to come back: it would flap.
        assert!(fits(need, with(need + MARGIN)));
        assert!(!room_is_back(need, with(need + MARGIN)));
        assert!(room_is_back(need, with(need + MARGIN + ROOM_EXTRA)));
        assert!(!room_is_back(need, with(need + MARGIN + ROOM_EXTRA - 1)));
        // The OS's own cut counts too.
        let cut = VideoMemory {
            budget: GIB,
            ..with(11 * GIB)
        };
        assert!(!room_is_back(need, cut));
    }

    #[test]
    fn the_home_card_is_the_first_discrete_one() {
        let devices = [dev("Vulkan0", true), dev("Vulkan1", false)];
        let gpus: Vec<Gpu<'_>> = devices
            .iter()
            .map(|device| Gpu {
                device,
                memory: None,
                speed: None,
            })
            .collect();
        assert_eq!(home(&gpus), Some(1));
        assert_eq!(home(&gpus[..1]), Some(0));
        assert_eq!(home(&[]), None);
    }

    #[test]
    fn a_loaded_model_is_judged_by_the_budget_alone() {
        let need = gpu_need(TURBO);
        assert!(!budget_too_low(need, need + MARGIN));
        assert!(budget_too_low(need, need + MARGIN - 1));
    }
}
