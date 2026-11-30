mod native;
mod topology;

use self::native::{MacDisplayObservation, MacNativeDisplayBatch, MacNativeDisplayRow};
use objc2::{Message as _, rc::Retained};
use objc2_app_kit::NSScreen;
use open_gpui::{
    Bounds, DevicePixels, DisplayId, Pixels, PlatformDisplay, PlatformDisplaySnapshot,
    PlatformPhysicalDisplayObservation, point, size,
};
use smallvec::SmallVec;
use std::{rc::Rc, sync::Arc, time::Duration};
use uuid::Uuid;

pub(crate) use self::topology::{
    MacDisplayTopologyFailure, MacDisplayTopologyHandle, MacDisplayTopologyRefresh,
    MacDisplayTopologyRetry, MacDisplayTopologySubscription,
};

/// Detached facts for one display in a committed macOS topology publication.
///
/// `CGDirectDisplayID` and `NSScreen` are deliberately absent because both are native adapter
/// inputs whose lifetime is shorter than a display-topology publication.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MacDisplay {
    display_id: DisplayId,
    uuid: Uuid,
    scale_factor: f32,
    bounds: Bounds<Pixels>,
    visible_bounds: Bounds<Pixels>,
    refresh_interval: Option<Duration>,
}

// Native construction rejects non-finite scale factors and geometry, so equality is reflexive.
impl Eq for MacDisplay {}

impl MacDisplay {
    pub(crate) fn scale_factor(self) -> f32 {
        self.scale_factor
    }

    pub(super) fn physical_observation(
        self,
        generation: u64,
        desktop_scale: f32,
    ) -> Option<PlatformPhysicalDisplayObservation> {
        if self.scale_factor != desktop_scale || !desktop_scale.is_finite() || desktop_scale <= 0.0
        {
            return None;
        }
        let scale = f64::from(desktop_scale);
        let project = |bounds: Bounds<Pixels>| {
            let left = f64::from(bounds.origin.x.as_f32()) * scale;
            let top = f64::from(bounds.origin.y.as_f32()) * scale;
            physical_bounds(
                left,
                top,
                left + f64::from(bounds.size.width.as_f32()) * scale,
                top + f64::from(bounds.size.height.as_f32()) * scale,
            )
        };
        PlatformPhysicalDisplayObservation::try_new(
            generation,
            self.id(),
            project(self.bounds)?,
            project(self.visible_bounds)?,
            desktop_scale,
        )
    }
}

pub(super) fn physical_bounds(
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
) -> Option<Bounds<DevicePixels>> {
    let coordinate = |value: f64| {
        (value.is_finite()
            && value.fract() == 0.0
            && value >= f64::from(i32::MIN)
            && value <= f64::from(i32::MAX))
        .then_some(DevicePixels(value as i32))
    };
    let left = coordinate(left)?;
    let top = coordinate(top)?;
    let width = coordinate(right)?.0.checked_sub(left.0)?;
    let height = coordinate(bottom)?.0.checked_sub(top.0)?;
    if width < 0 || height < 0 {
        return None;
    }
    Some(Bounds::new(
        point(left, top),
        size(DevicePixels(width), DevicePixels(height)),
    ))
}

impl PlatformDisplay for MacDisplay {
    fn id(&self) -> DisplayId {
        self.display_id
    }

    fn uuid(&self) -> anyhow::Result<Uuid> {
        Ok(self.uuid)
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    fn visible_bounds(&self) -> Bounds<Pixels> {
        self.visible_bounds
    }

    fn refresh_interval(&self) -> Option<Duration> {
        self.refresh_interval
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MacDisplayTopologyCandidate {
    displays: SmallVec<[MacDisplay; 4]>,
    primary_display_id: DisplayId,
}

impl MacDisplayTopologyCandidate {
    fn from_native() -> Result<Self, MacDisplayTopologyFailure> {
        Ok(MacNativeDisplayBatch::stable_from_native()?.candidate)
    }

    fn try_new(
        mut rows: SmallVec<[MacDisplayObservation; 4]>,
    ) -> Result<Self, MacDisplayTopologyFailure> {
        if rows.is_empty() {
            return Err(invalid_candidate("display topology is empty"));
        }

        let mut primary_display_id = None;
        for (index, row) in rows.iter().enumerate() {
            if row.screen_identity == 0 {
                return Err(invalid_candidate(
                    "display topology contains a null NSScreen object",
                ));
            }
            let display = row.display;
            if !native::display_facts_are_coherent(display) {
                return Err(invalid_candidate(format!(
                    "display {:?} has incoherent detached facts",
                    display.display_id
                )));
            }
            for previous in &rows[..index] {
                if previous.display.display_id == display.display_id {
                    return Err(invalid_candidate(format!(
                        "display topology contains duplicate identity {:?}",
                        display.display_id
                    )));
                }
                if previous.display.uuid == display.uuid {
                    return Err(invalid_candidate(format!(
                        "display topology contains duplicate provenance {}",
                        display.uuid
                    )));
                }
                if previous.native_display_id == row.native_display_id {
                    return Err(invalid_candidate(
                        "display topology contains duplicate native display identities",
                    ));
                }
                if previous.screen_identity == row.screen_identity {
                    return Err(invalid_candidate(
                        "display topology contains duplicate NSScreen objects",
                    ));
                }
            }
            if row.is_primary && primary_display_id.replace(display.display_id).is_some() {
                return Err(invalid_candidate(
                    "display topology contains more than one primary display",
                ));
            }
        }
        let Some(primary_display_id) = primary_display_id else {
            return Err(invalid_candidate(
                "display topology has no proven primary display",
            ));
        };

        rows.sort_unstable_by_key(|row| u64::from(row.display.display_id));
        Ok(Self {
            displays: rows.into_iter().map(|row| row.display).collect(),
            primary_display_id,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MacDisplayTopologySnapshot {
    generation: u64,
    displays: Arc<[MacDisplay]>,
    primary_display_id: DisplayId,
    desktop_scale: Option<f32>,
    physical_displays: Option<Arc<[PlatformPhysicalDisplayObservation]>>,
}

impl PartialEq for MacDisplayTopologySnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.displays == other.displays
            && self.primary_display_id == other.primary_display_id
    }
}

impl Eq for MacDisplayTopologySnapshot {}

impl MacDisplayTopologySnapshot {
    fn new(generation: u64, candidate: MacDisplayTopologyCandidate) -> Self {
        debug_assert_ne!(generation, 0);
        let displays: Arc<[MacDisplay]> = Arc::from(candidate.displays.into_vec());
        // Logical desktop origins have a single physical projection only when all displays
        // share a backing scale. Publication also requires exact bounds on every display.
        let desktop_scale = displays.first().and_then(|display| {
            let scale = display.scale_factor();
            displays
                .iter()
                .all(|display| display.scale_factor() == scale)
                .then_some(scale)
        });
        let physical_displays = desktop_scale.and_then(|scale| {
            displays
                .iter()
                .map(|display| display.physical_observation(generation, scale))
                .collect()
        });
        Self {
            generation,
            displays,
            primary_display_id: candidate.primary_display_id,
            desktop_scale,
            physical_displays,
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn platform_snapshot(&self) -> PlatformDisplaySnapshot {
        let snapshot = PlatformDisplaySnapshot::try_new(
            Some(self.generation),
            self.displays
                .iter()
                .copied()
                .map(|display| Rc::new(display) as Rc<dyn PlatformDisplay>)
                .collect(),
            Some(self.primary_display_id),
        )
        .expect("validated macOS topology must project to a valid platform snapshot");
        match self.physical_displays() {
            Some(displays) => snapshot
                .with_physical_displays(displays.to_vec())
                .expect("physical displays use the same validated topology"),
            None => snapshot,
        }
    }

    pub(super) fn physical_displays(&self) -> Option<&[PlatformPhysicalDisplayObservation]> {
        self.physical_displays.as_deref()
    }

    pub(super) fn physical_display(
        &self,
        id: DisplayId,
    ) -> Option<PlatformPhysicalDisplayObservation> {
        self.display(id)?
            .physical_observation(self.generation, self.desktop_scale?)
    }

    #[cfg(test)]
    fn primary_display(&self) -> MacDisplay {
        self.display(self.primary_display_id)
            .expect("validated display snapshots retain their primary display")
    }

    pub(crate) fn display(&self, display_id: DisplayId) -> Option<MacDisplay> {
        self.displays
            .iter()
            .copied()
            .find(|display| display.display_id == display_id)
    }

    /// Resolves a detached display identity to one callback-local `NSScreen` after proving that the
    /// complete native topology still matches this publication.
    pub(crate) fn resolve_native_target(
        &self,
        requested_display_id: Option<DisplayId>,
    ) -> Result<ValidatedMacDisplayTarget, MacDisplayTopologyFailure> {
        let display_id = requested_display_id.unwrap_or(self.primary_display_id);
        let expected_display = self
            .display(display_id)
            .ok_or(MacDisplayTopologyFailure::UnknownTarget(display_id))?;
        let batch = MacNativeDisplayBatch::stable_from_native()?;
        if !self.has_same_facts(&batch.candidate) {
            return Err(MacDisplayTopologyFailure::SnapshotChanged(self.generation));
        }
        let row = batch
            .into_row(display_id)
            .ok_or(MacDisplayTopologyFailure::UnknownTarget(display_id))?;
        if row.observation.display != expected_display {
            return Err(MacDisplayTopologyFailure::SnapshotChanged(self.generation));
        }
        Ok(ValidatedMacDisplayTarget {
            generation: self.generation,
            screen: row.screen,
            display: row.observation.display,
        })
    }

    /// Validates one callback-provided `NSScreen` against this immutable publication without
    /// re-enumerating the complete desktop topology.
    pub(crate) fn validate_native_screen(
        &self,
        screen: &NSScreen,
    ) -> Result<ValidatedMacDisplayTarget, MacDisplayTopologyFailure> {
        let row = MacNativeDisplayRow::observe(screen.retain())?;
        let generation = self.validate_native_observation(row.observation)?;
        Ok(ValidatedMacDisplayTarget {
            generation,
            screen: row.screen,
            display: row.observation.display,
        })
    }

    fn validate_native_observation(
        &self,
        row: MacDisplayObservation,
    ) -> Result<u64, MacDisplayTopologyFailure> {
        let expected_display = self
            .display(row.display.display_id)
            .ok_or(MacDisplayTopologyFailure::SnapshotChanged(self.generation))?;
        if row.display != expected_display
            || row.is_primary != (row.display.display_id == self.primary_display_id)
        {
            return Err(MacDisplayTopologyFailure::SnapshotChanged(self.generation));
        }
        Ok(self.generation)
    }

    fn has_same_facts(&self, candidate: &MacDisplayTopologyCandidate) -> bool {
        self.primary_display_id == candidate.primary_display_id
            && self.displays.as_ref() == candidate.displays.as_slice()
    }
}

/// Ephemeral native target validated against one display publication.
///
/// Callers must consume the `NSScreen` during the current native operation and retain only
/// [`MacDisplay`] plus [`Self::generation`] across callbacks.
#[derive(Debug)]
pub(crate) struct ValidatedMacDisplayTarget {
    generation: u64,
    screen: Retained<NSScreen>,
    display: MacDisplay,
}

impl ValidatedMacDisplayTarget {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn screen(&self) -> &NSScreen {
        &self.screen
    }

    pub(crate) fn display(&self) -> MacDisplay {
        self.display
    }
}

fn empty_platform_display_snapshot() -> PlatformDisplaySnapshot {
    PlatformDisplaySnapshot::try_new(None, Vec::new(), None)
        .expect("an empty legacy display projection is valid")
}

fn display_id_from_uuid(uuid: Uuid) -> DisplayId {
    DisplayId::new(uuid.as_u64_pair().0)
}

fn invalid_candidate(message: impl Into<Arc<str>>) -> MacDisplayTopologyFailure {
    MacDisplayTopologyFailure::InvalidCandidate(message.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        MacDisplay, MacDisplayTopologyCandidate, MacDisplayTopologyFailure,
        MacDisplayTopologySnapshot, display_id_from_uuid, native::MacDisplayObservation,
    };
    use open_gpui::{Bounds, DevicePixels, PlatformDisplay, point, px, size};
    use smallvec::{SmallVec, smallvec};
    use uuid::Uuid;

    pub(crate) fn display(
        provenance: u128,
        origin_x: f32,
        origin_y: f32,
        scale_factor: f32,
        visible_width: f32,
    ) -> MacDisplay {
        let uuid = Uuid::from_u128(provenance);
        let bounds = Bounds::new(
            point(px(origin_x), px(origin_y)),
            size(px(1_920.0), px(1_080.0)),
        );
        MacDisplay {
            display_id: display_id_from_uuid(uuid),
            uuid,
            scale_factor,
            bounds,
            visible_bounds: Bounds::new(bounds.origin, size(px(visible_width), px(1_040.0))),
            refresh_interval: None,
        }
    }

    fn row(native_display_id: u32, display: MacDisplay, is_primary: bool) -> MacDisplayObservation {
        MacDisplayObservation {
            screen_identity: native_display_id as usize,
            native_display_id,
            display,
            is_primary,
        }
    }

    fn candidate(primary: MacDisplay, secondary: MacDisplay) -> MacDisplayTopologyCandidate {
        MacDisplayTopologyCandidate::try_new(smallvec![
            row(1, primary, true),
            row(2, secondary, false),
        ])
        .unwrap()
    }

    #[test]
    fn candidate_rejects_empty_duplicate_and_ambiguous_primary_batches() {
        assert!(matches!(
            MacDisplayTopologyCandidate::try_new(SmallVec::new()),
            Err(MacDisplayTopologyFailure::InvalidCandidate(_))
        ));

        let primary = display(1_u128 << 64, -1_920.0, -240.0, 1.0, 1_920.0);
        let secondary = display(2_u128 << 64, 0.0, 0.0, 2.0, 1_880.0);
        assert!(matches!(
            MacDisplayTopologyCandidate::try_new(smallvec![
                row(1, primary, true),
                row(1, secondary, false),
            ]),
            Err(MacDisplayTopologyFailure::InvalidCandidate(message))
                if message.as_ref() == "display topology contains duplicate native display identities"
        ));
        let duplicated_screen = MacDisplayObservation {
            screen_identity: 1,
            ..row(2, secondary, false)
        };
        assert!(matches!(
            MacDisplayTopologyCandidate::try_new(smallvec![
                row(1, primary, true),
                duplicated_screen
            ]),
            Err(MacDisplayTopologyFailure::InvalidCandidate(message))
                if message.as_ref() == "display topology contains duplicate NSScreen objects"
        ));
        assert!(matches!(
            MacDisplayTopologyCandidate::try_new(smallvec![
                row(1, primary, true),
                row(2, secondary, true),
            ]),
            Err(MacDisplayTopologyFailure::InvalidCandidate(_))
        ));

        let colliding_uuid = display((1_u128 << 64) | 1, 1_920.0, 0.0, 1.0, 1_920.0);
        assert_ne!(primary.uuid().unwrap(), colliding_uuid.uuid().unwrap());
        assert_eq!(primary.id(), colliding_uuid.id());
        assert!(matches!(
            MacDisplayTopologyCandidate::try_new(smallvec![
                row(1, primary, true),
                row(2, colliding_uuid, false),
            ]),
            Err(MacDisplayTopologyFailure::InvalidCandidate(message))
                if message.starts_with("display topology contains duplicate identity")
        ));

        let invalid_scale = display(3_u128 << 64, 1_920.0, 0.0, f32::NAN, 1_920.0);
        assert!(matches!(
            MacDisplayTopologyCandidate::try_new(smallvec![row(3, invalid_scale, true)]),
            Err(MacDisplayTopologyFailure::InvalidCandidate(_))
        ));
    }

    #[test]
    fn candidate_is_order_independent_and_preserves_signed_origins() {
        let primary = display(1_u128 << 64, 0.0, 0.0, 2.0, 1_880.0);
        let secondary = display(2_u128 << 64, -1_920.0, -1_080.0, 1.0, 1_920.0);
        let forward = MacDisplayTopologyCandidate::try_new(smallvec![
            row(1, primary, true),
            row(2, secondary, false),
        ])
        .unwrap();
        let reverse = MacDisplayTopologyCandidate::try_new(smallvec![
            row(2, secondary, false),
            row(1, primary, true),
        ])
        .unwrap();

        assert_eq!(forward, reverse);
        let snapshot = MacDisplayTopologySnapshot::new(1, forward);
        assert_eq!(
            snapshot.display(secondary.id()).unwrap().bounds().origin.y,
            px(-1_080.0)
        );
    }

    #[test]
    fn platform_snapshot_publishes_the_complete_retina_work_area_roster() {
        let primary = display(1_u128 << 64, 0.0, 0.0, 2.0, 1_880.0);
        let secondary = display(2_u128 << 64, -1_920.0, -1_080.0, 2.0, 1_920.0);
        let topology = MacDisplayTopologySnapshot::new(7, candidate(primary, secondary));
        let platform = topology.platform_snapshot();
        let physical = platform.physical_displays().unwrap();
        assert_eq!(physical.len(), 2);
        let primary = physical
            .iter()
            .find(|row| row.display_id() == primary.id())
            .unwrap();
        let secondary = physical
            .iter()
            .find(|row| row.display_id() == secondary.id())
            .unwrap();
        assert_eq!(primary.topology_generation(), 7);
        assert_eq!(
            primary.visible_bounds().size,
            size(DevicePixels(3_760), DevicePixels(2_080))
        );
        assert_eq!(
            secondary.bounds().origin,
            point(DevicePixels(-3_840), DevicePixels(-2_160))
        );
        assert_eq!(secondary.scale_factor(), 2.0);
    }

    #[test]
    fn platform_snapshot_withholds_an_inexact_physical_roster() {
        let primary = display(1_u128 << 64, 0.0, 0.0, 2.0, 1_880.0);
        for (scale, width, primary_exact) in [(1.0, 1_920.0, false), (2.0, 1_880.25, true)] {
            let secondary = display(2_u128 << 64, -1_920.0, 0.0, scale, width);
            let topology = MacDisplayTopologySnapshot::new(7, candidate(primary, secondary));
            let platform = topology.platform_snapshot();
            assert_eq!(platform.displays().len(), 2);
            assert!(platform.physical_displays().is_none());
            assert_eq!(
                topology.physical_display(primary.id()).is_some(),
                primary_exact
            );
            assert!(topology.physical_display(secondary.id()).is_none());
        }
    }

    #[test]
    fn callback_validation_rejects_reused_native_identity_with_new_provenance() {
        let primary = display(1_u128 << 64, 0.0, 0.0, 2.0, 1_880.0);
        let secondary = display(2_u128 << 64, 1_920.0, 0.0, 1.0, 1_920.0);
        let snapshot = MacDisplayTopologySnapshot::new(1, candidate(primary, secondary));

        assert_eq!(
            snapshot
                .validate_native_observation(row(2, secondary, false))
                .unwrap(),
            1
        );
        for provenance in [3_u128 << 64, (2_u128 << 64) | 1] {
            let replacement = display(provenance, 1_920.0, 0.0, 1.0, 1_920.0);
            assert_ne!(replacement.uuid().unwrap(), secondary.uuid().unwrap());
            assert!(matches!(
                snapshot.validate_native_observation(row(2, replacement, false)),
                Err(MacDisplayTopologyFailure::SnapshotChanged(1))
            ));
        }
    }

    #[test]
    fn test_rows_never_publish_null_screen_identity() {
        let primary = display(1_u128 << 64, 0.0, 0.0, 2.0, 1_880.0);
        let row = MacDisplayObservation {
            screen_identity: 0,
            native_display_id: 1,
            display: primary,
            is_primary: true,
        };
        assert!(matches!(
            MacDisplayTopologyCandidate::try_new(smallvec![row]),
            Err(MacDisplayTopologyFailure::InvalidCandidate(_))
        ));
    }
}
