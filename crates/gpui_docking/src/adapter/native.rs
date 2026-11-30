//! Physical GPUI transport for the session owned by `SharedHost`.
//!
//! Integration order:
//! 1. Enroll with `NativeBridge::enable` instead of `enable_host_pointer`.
//! 2. Bind application windows with `bind_window`; use `NativeCallbacks::open`
//!    inside the child-window factory to install callbacks before the first draw.
//! 3. Call `collect(&mut session)` before `begin_native_host_frame`. Resolve native
//!    receiver queries against U5's original presented artifacts in that frame.
//! 4. Move each committed report into `accept_report`. Outside every `SharedHost`
//!    borrow, call `dispatch_effects(factory, cx)` and `drive_shutdown(cx)`.
//! 5. Keep U5's one exact submission ticket per real window. `watch_submission`
//!    only forwards its actual terminal snapshot; it never acknowledges outputs.
//! 6. After U5 has retired a binding's output/callback owners, seal its callbacks
//!    and call `quiesce_binding`. Native terminal alone cannot prove this boundary.
//!
//! This module owns no layout, selection, drag reducer, renderer, or event loop.
//! Create preparation, first-live admission, logical removal, capture release,
//! renderer shutdown and actual native destruction remain distinct facts.

mod desktop;
mod gpui;
mod input;
mod transport;

#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    collections::{BTreeSet, VecDeque},
    rc::Rc,
};

use dockspace::runtime::{
    DockspaceRuntimeError, DockspaceSession, HostFrameReport, NativeEffectOutbox,
    NativeEffectRequest, NativeHostCapabilities, NativeHostCapability, NativePointerId,
    NativePointerRoster, NativeSurfaceBinding, NativeSurfaceCloseAction, NativeSurfaceCloseRequest,
    NativeWindowBinding, NativeWindowFacts, NativeWindows, NativeWorkAreaRoster,
};
use open_gpui::{
    AnyWindowHandle, App, NativeCapturedDragReleaseBarrier, NativeCapturedDragReleaseTerminal,
    WindowFrameSubmissionSnapshot, WindowOpenFailureStage,
};
use thiserror::Error;

pub use gpui::{NativeCallbacks, NativeGeometry, NativeOpenFailure, NativeWindowRequest};
pub(crate) use input::native_capture_owner;
pub use input::{NativeCapture, NativePointerFacts};
pub(super) use transport::{GPUI_MOUSE_POINTER, MousePressLane};
pub use transport::{NativeTransport, NativeTransportInspection};

/// Facts delivered to the host without acknowledging its semantic outputs.
#[derive(Debug)]
pub enum NativeReport {
    /// The original release packet was accepted by the native FIFO.
    /// This is not the independent capture-release terminal or a create acknowledgement.
    CapturedRelease {
        /// Original source and drag generation from the accepted callback.
        capture: NativeCapture,
        /// Physical coordinates frozen by that callback, when available.
        frame: Option<open_gpui::PlatformNativePointerPhysicalFrame>,
    },
    /// GPUI completed the original window-owned submission ticket.
    Submission {
        /// Original core-owned native window lifetime.
        binding: NativeWindowBinding,
        /// Actual GPUI ticket outcome, including its exact accepted/submitted generations.
        snapshot: WindowFrameSubmissionSnapshot,
    },
    /// Core admitted the exact first-live output; staging can now retire.
    Admitted(NativeSurfaceBinding),
    /// An ordinary native close is awaiting the application's allow/veto/defer policy.
    CloseRequested(NativeSurfaceCloseRequest),
    /// GPUI removed the logical window; native destruction remains outstanding.
    LogicalClosed(NativeWindowBinding),
    /// GPUI delivered the exact native terminal callback.
    NativeTerminal(NativeWindowBinding),
    /// The original GPUI capture-release authority completed independently.
    CaptureTerminal {
        /// Lifetime whose capture operation produced this callback.
        binding: NativeWindowBinding,
        /// GPUI's original source, drag and release identities.
        barrier: NativeCapturedDragReleaseBarrier,
        /// Actual release result; Failed supplies no native release proof.
        terminal: NativeCapturedDragReleaseTerminal,
    },
    /// A native create failed at the original GPUI transaction stage.
    OpenFailed {
        /// Exact core request affected by the failed transaction.
        binding: NativeSurfaceBinding,
        /// Original GPUI create/rollback stage, when supplied by the factory.
        stage: Option<WindowOpenFailureStage>,
        /// Diagnostic from the original window factory.
        message: String,
        /// Original GPUI rollback receipt, kept through renderer and native retirement.
        retirement_ticket: Option<open_gpui::WindowPresentationShutdownTicket>,
    },
    /// A callback still carries an earlier provider/window incarnation.
    StaleCallback(NativeWindowBinding),
    /// The application must retire U5's exact outputs before host quiescence.
    RetirePlacement(NativeSurfaceBinding),
    /// The anchor froze admission before dependent windows start draining.
    GroupShutdownRequested,
    /// A real host operation lacks the original platform authority it requires.
    Unsupported {
        /// Operation that the host could not prove or execute.
        operation: &'static str,
    },
}

/// Application policy for an ordinary close; forced group shutdown bypasses it.
#[derive(Clone, Copy, Debug)]
pub enum NativeCloseDecision {
    /// Starts the core-owned close plan with the selected content disposition.
    Allow(NativeSurfaceCloseAction),
    /// Cancels the exact intercepted native close edge.
    Veto,
    /// Retains the original unresolved edge for a later application decision.
    Defer,
}

/// A bridge error retains its queued input or effect for explicit recovery.
#[derive(Debug, Error)]
pub enum NativeBridgeError {
    /// Application-owned creation was rejected after an original primary failure.
    #[error(transparent)]
    Admission(#[from] super::DockHostAdmissionError),
    /// The sole semantic runtime rejected an ingress or lifecycle operation.
    #[error(transparent)]
    Core(#[from] DockspaceRuntimeError),
    /// The affine native result remains queued for a later successful prefix.
    #[error("native effect report could not be recorded: {0:?}")]
    EffectReport(dockspace::runtime::NativeHostErrorKind),
    /// No exact current physical callback route matches the supplied identity.
    #[error("native binding is unavailable or belongs to another bridge")]
    UnknownBinding,
    /// A physical window cannot belong to two native lifetimes in one bridge.
    #[error("the GPUI window is already bound to another native lifetime")]
    WindowAlreadyBound,
    /// Group shutdown has frozen admission for this provider lifetime.
    #[error("the native bridge is draining its window group")]
    Draining,
    /// At least one original output, callback, capture or native owner remains.
    #[error("native callbacks, outputs, effects or capture are not yet quiescent")]
    NotQuiescent,
    /// GPUI refused the original dependent-before-anchor retirement relation.
    #[error("GPUI rejected the exact native retirement dependencies: {0:?}")]
    Dependencies(open_gpui::NativeWindowRetirementDependencyError),
    /// The owning GPUI update or pointer operation returned an error.
    #[error("the GPUI window update could not run: {0}")]
    WindowUpdate(String),
}

/// A factory receives the exact core request and installs callbacks during root construction.
///
/// `NativeCallbacks::open` provides the ordinary GPUI implementation. Custom factories
/// must retain GPUI's original create/rollback and presentation-shutdown authority.
pub type NativeWindowFactory<'factory> = dyn FnMut(
        NativeWindowRequest,
        &NativeCallbacks,
        &mut App,
    ) -> Result<AnyWindowHandle, NativeOpenFailure>
    + 'factory;

/// Physical bindings and ordered transport for one managed native provider.
pub struct NativeBridge {
    transport: NativeTransport,
    windows: NativeWindows<open_gpui::WindowId, NativeCallbacks>,
    opening: Option<NativeCallbacks>,
    effects: NativeEffectOutbox<gpui::PendingDispatch>,
    reports: VecDeque<NativeReport>,
    geometry: Option<Rc<NativeGeometry>>,
    capabilities: NativeHostCapabilities,
    retired_placements: BTreeSet<NativeSurfaceBinding>,
    anchor: Option<NativeWindowBinding>,
    draining: bool,
    work_areas: NativeWorkAreaRoster,
    desktop: desktop::DesktopObservation,
    roster_pending_commit: bool,
    inventory_needs_refresh: Cell<bool>,
    // Original captured packet from the accepted FIFO prefix, never a later cursor query.
    captured_pointer: Option<CapturedPointer>,
}

struct CapturedPointer {
    binding: NativeWindowBinding,
    pointer: NativePointerId,
    capture: NativeCapture,
    frame: Option<open_gpui::PlatformNativePointerPhysicalFrame>,
}

impl NativeBridge {
    /// Enrolls the sole managed producer. A local host-pointer session cannot be reused.
    ///
    /// Pass an independently observed initial pointer roster, or `Unknown`. Do not
    /// fabricate an empty roster. Optional desktop capabilities require their real
    /// platform adapters; `gpui_capabilities` gives a conservative starting point.
    pub fn enable(
        session: &mut DockspaceSession,
        transport: NativeTransport,
        capabilities: NativeHostCapabilities,
        geometry: Option<Rc<NativeGeometry>>,
    ) -> Result<Self, NativeBridgeError> {
        Self::enable_with_roster(
            session,
            transport,
            NativePointerRoster::Unknown,
            capabilities,
            geometry,
        )
    }

    /// Uses an actual enrollment-time button/capture checkpoint.
    pub fn enable_with_roster(
        session: &mut DockspaceSession,
        transport: NativeTransport,
        roster: NativePointerRoster,
        capabilities: NativeHostCapabilities,
        geometry: Option<Rc<NativeGeometry>>,
    ) -> Result<Self, NativeBridgeError> {
        session.enable_managed_native_host(roster)?;
        session.configure_managed_native_capabilities(capabilities)?;
        Ok(Self {
            transport,
            windows: NativeWindows::new(),
            opening: None,
            effects: NativeEffectOutbox::default(),
            reports: VecDeque::new(),
            geometry,
            capabilities,
            retired_placements: BTreeSet::new(),
            anchor: None,
            draining: false,
            work_areas: NativeWorkAreaRoster::Unknown,
            desktop: desktop::DesktopObservation::default(),
            roster_pending_commit: false,
            inventory_needs_refresh: Cell::new(false),
            captured_pointer: None,
        })
    }

    /// Maps declared GPUI backend support without granting event-time facts.
    pub fn gpui_capabilities(cx: &App) -> NativeHostCapabilities {
        let viewport = cx.viewport_capabilities();
        let mut capabilities = NativeHostCapabilities::none_supported()
            .with(NativeHostCapability::AuthoritativeInventory)
            .with(NativeHostCapability::CloseCancellation);
        if viewport.platform_viewport_windows {
            capabilities = capabilities.with(NativeHostCapability::NativeWindowLifecycle);
        }
        if viewport.window_hit_stack {
            capabilities = capabilities.with(NativeHostCapability::HoveredWindow);
        }
        if viewport.native_pointer_desktop_position {
            capabilities = capabilities.with(NativeHostCapability::DesktopPointerPosition);
        }
        if viewport.native_pointer_button_state {
            capabilities = capabilities.with(NativeHostCapability::AuthoritativeButtonState);
        }
        // A topology may temporarily lack exact physical bounds, for example with mixed DPI.
        // The provider can publish a complete roster after the desktop changes.
        if viewport.display_work_area || cx.display_snapshot().physical_displays().is_some() {
            capabilities = capabilities.with(NativeHostCapability::WorkArea);
        }
        if cx.window_capabilities().activation
            == open_gpui::PlatformWindowActivationSupport::Observed
            && !matches!(
                cx.focused_window(),
                open_gpui::PlatformFocusedWindow::Unavailable
            )
        {
            capabilities = capabilities
                .with(NativeHostCapability::GlobalFocusObservation)
                .with(NativeHostCapability::WindowActivationControl);
        }
        capabilities
    }

    /// Returns the callback queue; it carries no `SharedHost` or session borrow.
    pub fn transport(&self) -> NativeTransport {
        self.transport.clone()
    }

    /// Reads the physical route without lending a mutable semantic owner.
    pub fn callbacks(&self, binding: NativeWindowBinding) -> Option<NativeCallbacks> {
        self.windows
            .get(binding)
            .or_else(|| {
                self.opening
                    .as_ref()
                    .filter(|callbacks| callbacks.binding() == binding)
            })
            .cloned()
    }

    /// Looks up the exact native lifetime using the full GPUI window id.
    pub fn binding_for_window(&self, window: open_gpui::WindowId) -> Option<NativeWindowBinding> {
        self.windows.binding(window)
    }

    /// Returns callback custody without borrowing the host's session.
    pub fn callbacks_for_window(&self, window: open_gpui::WindowId) -> Option<NativeCallbacks> {
        self.binding_for_window(window)
            .and_then(|binding| self.callbacks(binding))
    }

    /// Binds a committed application window to its exact core-minted lifetime.
    ///
    /// Register roots in the session and commit that registration before binding.
    /// Several surface placements may share this one physical binding.
    pub fn bind_window(
        &mut self,
        binding: NativeWindowBinding,
        window: AnyWindowHandle,
        anchor: bool,
        cx: &mut App,
    ) -> Result<NativeCallbacks, NativeBridgeError> {
        window
            .update(cx, |_, window, cx| {
                self.bind_window_current(binding, window, anchor, cx)
            })
            .map_err(|error| NativeBridgeError::WindowUpdate(error.to_string()))?
    }

    /// Installs a root's callbacks inside its original GPUI root construction/update.
    pub fn bind_window_current(
        &mut self,
        binding: NativeWindowBinding,
        window: &mut open_gpui::Window,
        anchor: bool,
        cx: &mut App,
    ) -> Result<NativeCallbacks, NativeBridgeError> {
        if self.draining || self.transport.is_frozen() {
            return Err(NativeBridgeError::Draining);
        }
        if self.opening.is_some() {
            return Err(NativeBridgeError::NotQuiescent);
        }
        let owner = window.window_handle().window_id();
        if self.windows.get(binding).is_some() || self.windows.binding(owner).is_some() {
            return Err(NativeBridgeError::WindowAlreadyBound);
        }
        if anchor && self.anchor.is_some() {
            return Err(NativeBridgeError::WindowAlreadyBound);
        }
        let callbacks =
            NativeCallbacks::new(binding, self.transport.clone(), self.geometry.clone());
        callbacks.allow_preparation();
        if anchor {
            callbacks.set_anchor();
        }
        callbacks.install(window, cx)?;
        self.windows
            .insert(binding, owner, callbacks.clone())
            .map_err(|_| NativeBridgeError::WindowAlreadyBound)?;
        if anchor {
            self.anchor = Some(binding);
        }
        self.refresh_dependencies(cx)?;
        Ok(callbacks)
    }

    /// Consumes one committed report, installing its roster and effects in core order.
    ///
    /// Admissions, close edges and placement retirement are consumed once, even
    /// after permanent binding quiescence has reclaimed the retirement state.
    ///
    /// ```
    /// use dockspace::runtime::HostFrameReport;
    /// use open_gpui_docking::adapter::native::NativeBridge;
    ///
    /// fn deliver(bridge: &mut NativeBridge, report: HostFrameReport) {
    ///     bridge.accept_report(report);
    /// }
    /// ```
    ///
    /// The consumed report cannot be replayed:
    ///
    /// ```compile_fail
    /// use dockspace::runtime::HostFrameReport;
    /// use open_gpui_docking::adapter::native::NativeBridge;
    ///
    /// fn replay(bridge: &mut NativeBridge, report: HostFrameReport) {
    ///     bridge.accept_report(report);
    ///     bridge.accept_report(report);
    /// }
    /// ```
    pub fn accept_report(&mut self, mut report: HostFrameReport) {
        for continuation in report.native_root_continuations() {
            let before = continuation.predecessor();
            let after = continuation.successor();
            if matches!(self.windows.continue_root(*continuation), Ok(true)) {
                // The committed replacement settles the old Root's effects.
                // The predecessor ticket cannot publish facts for the successor.
                drop(self.effects.retire_continued_window(*continuation));
                if let Some(callbacks) = self.windows.get(after.window()) {
                    callbacks.continue_root(after.window());
                }
                if self.anchor == Some(before.window()) {
                    self.anchor = Some(after.window());
                }
            }
            if self.retired_placements.insert(before) {
                self.reports
                    .push_back(NativeReport::RetirePlacement(before));
            }
        }
        for binding in report.native_placement_detachments() {
            if self.retired_placements.insert(*binding) {
                self.reports
                    .push_back(NativeReport::RetirePlacement(*binding));
            }
        }
        self.update_root_close_authority(report.native_bindings());
        for binding in report.native_admissions() {
            self.reports.push_back(NativeReport::Admitted(*binding));
        }
        for outcome in report.inputs() {
            match outcome {
                dockspace::runtime::HostInputOutcome::NativePlatformSnapshotApplied {
                    close_requests,
                }
                | dockspace::runtime::HostInputOutcome::NativeCloseObservationApplied {
                    close_requests,
                } => {
                    self.reports.extend(
                        close_requests
                            .iter()
                            .copied()
                            .map(NativeReport::CloseRequested),
                    );
                }
                _ => {}
            }
        }
        self.enqueue_effects(report.take_native_effects());
    }

    /// Appends already extracted requests without deduplication or reordering.
    pub fn enqueue_effects(&mut self, effects: impl IntoIterator<Item = NativeEffectRequest>) {
        self.effects.enqueue(effects);
    }

    /// Resolves one core-issued close edge; `Defer` retains the original edge unchanged.
    pub fn decide_close(
        &mut self,
        session: &mut DockspaceSession,
        close: NativeSurfaceCloseRequest,
        decision: NativeCloseDecision,
    ) -> Result<(), NativeBridgeError> {
        if self.draining || self.transport.is_frozen() {
            return Err(NativeBridgeError::Draining);
        }
        match decision {
            NativeCloseDecision::Allow(action) => {
                session.request_native_surface_close(close, action)?
            }
            NativeCloseDecision::Veto => session.cancel_native_surface_close(close)?,
            NativeCloseDecision::Defer => {}
        }
        Ok(())
    }

    /// Drains reports independently of ingress retry failures.
    pub fn take_reports(&mut self) -> Vec<NativeReport> {
        self.reports.drain(..).collect()
    }

    pub(super) fn pop_report(&mut self) -> Option<NativeReport> {
        self.reports.pop_front()
    }

    pub(super) fn retry_report(&mut self, report: NativeReport) {
        self.reports.push_front(report);
    }

    /// Reports whether every physical and transport owner in this generation has retired.
    pub fn is_quiescent(&self) -> bool {
        self.windows.is_empty()
            && self.opening.is_none()
            && self.effects.is_empty()
            && self.retired_placements.is_empty()
            && self.reports.is_empty()
            && self.transport.is_empty()
            && self.transport.callbacks_idle()
    }

    pub(super) fn snapshot(
        &self,
        session: &DockspaceSession,
        replacement: Option<(NativeWindowBinding, NativeWindowFacts)>,
    ) -> Option<Vec<(NativeWindowBinding, NativeWindowFacts)>> {
        let mut observations = Vec::new();
        for binding in session.native_window_bindings() {
            let facts = replacement
                .filter(|(window, _)| *window == binding)
                .map(|(_, facts)| facts)
                .or_else(|| self.windows.get(binding).and_then(NativeCallbacks::facts))?;
            observations.push((binding, facts));
        }
        if let Some((binding, facts)) = replacement
            && !observations.iter().any(|(window, _)| *window == binding)
            && session.recognizes_native_window_binding(binding)
        {
            observations.push((binding, facts));
        }
        Some(observations)
    }

    fn register_opening(&mut self) -> Result<(), NativeBridgeError> {
        let Some(callbacks) = self.opening.take() else {
            return Ok(());
        };
        let Some(window) = callbacks.window_id() else {
            self.opening = Some(callbacks);
            return Err(NativeBridgeError::UnknownBinding);
        };
        if let Err(error) = self.windows.insert(callbacks.binding(), window, callbacks) {
            self.opening = Some(error.into_value());
            return Err(NativeBridgeError::WindowAlreadyBound);
        }
        Ok(())
    }
}
