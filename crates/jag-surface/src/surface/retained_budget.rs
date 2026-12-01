//! Retina windows can have a visible layer working set larger than 32 MiB, and
//! so can phones: mobile web composition keeps layers in `Rgba16Float` (8 bytes
//! a pixel), and every clip splits a page into its own tile runs. A 720×1600
//! Android screen of list rows needed ~110–140 layers a frame; at 32 MiB the
//! LRU evicted 35–60 of them every frame and re-rasterized them the next
//! (1.1–1.8 Mpx a frame, 170–410 ms of CPU). Grow the default from observed
//! demand on those platforms; explicit budgets stay authoritative.
use std::collections::HashMap;

use jag_draw::ExternalTextureId;

const DEFAULT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ADAPTIVE_BYTES: u64 = 128 * 1024 * 1024;
/// Frames of lower demand before the adaptive budget comes down to it. Long
/// enough that alternating screens or a scroll pause never reallocate; short
/// enough that leaving a heavy screen hands the memory back within seconds.
const SHRINK_AFTER_FRAMES: u32 = 240;

pub(super) struct RetainedBudget {
    bytes: u64,
    adaptive: bool,
    requested: HashMap<ExternalTextureId, u64>,
    /// Consecutive frames whose desired budget was below `bytes`.
    quiet_frames: u32,
    /// The most any of those frames desired.
    quiet_peak: u64,
}

impl Default for RetainedBudget {
    fn default() -> Self {
        Self {
            bytes: DEFAULT_BYTES,
            adaptive: cfg!(any(
                target_os = "macos",
                target_os = "android",
                target_os = "ios"
            )),
            requested: HashMap::new(),
            quiet_frames: 0,
            quiet_peak: 0,
        }
    }
}

impl RetainedBudget {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn observe(&mut self, id: ExternalTextureId, charge: u64) {
        if self.adaptive {
            self.requested
                .entry(id)
                .and_modify(|old| *old = (*old).max(charge))
                .or_insert(charge);
        }
    }

    pub fn begin_frame(&mut self) {
        if self.adaptive {
            let demand = self
                .requested
                .values()
                .copied()
                .fold(0, u64::saturating_add);
            // Keep one quarter of headroom for newly exposed scroll tiles.
            // Growth is immediate; shrinking waits for a run of quieter frames
            // and then comes down to the most any of them wanted, so screens
            // that alternate never reallocate. clear() also resets the budget.
            let desired = demand
                .saturating_add(demand / 4)
                .clamp(DEFAULT_BYTES, MAX_ADAPTIVE_BYTES);
            if desired >= self.bytes {
                self.bytes = desired;
                self.quiet_frames = 0;
                self.quiet_peak = 0;
            } else {
                self.quiet_frames += 1;
                self.quiet_peak = self.quiet_peak.max(desired);
                if self.quiet_frames >= SHRINK_AFTER_FRAMES {
                    self.bytes = self.quiet_peak;
                    self.quiet_frames = 0;
                    self.quiet_peak = 0;
                }
            }
        }
        self.requested.clear();
    }

    pub fn clear(&mut self) {
        self.requested.clear();
        self.quiet_frames = 0;
        self.quiet_peak = 0;
        if self.adaptive {
            self.bytes = DEFAULT_BYTES;
        }
    }

    pub fn set(&mut self, bytes: u64) {
        self.adaptive = false;
        self.bytes = bytes;
        self.requested.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adaptive() -> RetainedBudget {
        RetainedBudget {
            adaptive: true,
            ..Default::default()
        }
    }

    #[test]
    fn working_set_is_deduplicated_and_gets_scroll_headroom() {
        let mut budget = adaptive();
        for _ in 0..4 {
            budget.observe(ExternalTextureId(1), 40 * 1024 * 1024);
        }
        budget.begin_frame();
        assert_eq!(budget.bytes(), 50 * 1024 * 1024);
        budget.begin_frame();
        assert_eq!(budget.bytes(), 50 * 1024 * 1024);
        budget.clear();
        assert_eq!(budget.bytes(), DEFAULT_BYTES);
    }

    #[test]
    fn oversized_working_set_is_bounded_without_overflow() {
        let mut budget = adaptive();
        budget.observe(ExternalTextureId(1), u64::MAX);
        budget.observe(ExternalTextureId(2), u64::MAX);
        budget.begin_frame();
        assert_eq!(budget.bytes(), MAX_ADAPTIVE_BYTES);
    }

    #[test]
    fn explicit_budgets_including_disabled_never_grow() {
        for bytes in [0, 4096, DEFAULT_BYTES] {
            let mut budget = adaptive();
            budget.set(bytes);
            budget.observe(ExternalTextureId(1), MAX_ADAPTIVE_BYTES);
            budget.begin_frame();
            budget.clear();
            assert_eq!(budget.bytes(), bytes);
        }
    }

    #[test]
    fn the_budget_comes_down_after_a_run_of_lower_demand() {
        // Review jag#7 D1: the adaptive budget only ever grew.
        let mut budget = adaptive();
        budget.observe(ExternalTextureId(1), 80 * 1024 * 1024);
        budget.begin_frame();
        assert_eq!(budget.bytes(), 100 * 1024 * 1024);
        for frame in 0..SHRINK_AFTER_FRAMES {
            budget.observe(ExternalTextureId(1), 40 * 1024 * 1024);
            budget.begin_frame();
            if frame + 1 < SHRINK_AFTER_FRAMES {
                assert_eq!(budget.bytes(), 100 * 1024 * 1024, "frame {frame}");
            }
        }
        assert_eq!(budget.bytes(), 50 * 1024 * 1024);
    }

    #[test]
    fn a_busy_frame_inside_the_quiet_run_restarts_it() {
        let mut budget = adaptive();
        budget.observe(ExternalTextureId(1), 80 * 1024 * 1024);
        budget.begin_frame();
        for _ in 0..(SHRINK_AFTER_FRAMES - 1) {
            budget.begin_frame();
        }
        budget.observe(ExternalTextureId(1), 80 * 1024 * 1024);
        budget.begin_frame();
        for _ in 0..(SHRINK_AFTER_FRAMES - 1) {
            budget.begin_frame();
        }
        assert_eq!(budget.bytes(), 100 * 1024 * 1024);
        budget.begin_frame();
        assert_eq!(budget.bytes(), DEFAULT_BYTES, "never below the default");
    }
}
