use crate::macos::{
    AppKitFrames, BoolExt, DisplayLinkError, FrameLinkGeneration, MacDisplay,
    MacDisplayTopologyHandle, MacDisplayTopologySnapshot, MacDisplayTopologySubscription, NSRange,
    NSStringExt, TISCopyCurrentKeyboardInputSource, TISGetInputSourceProperty,
    ValidatedMacDisplayTarget, WindowFrameSource, events::platform_input_from_native,
    kTISPropertyInputSourceIsASCIICapable, kTISPropertyInputSourceType, kTISTypeKeyboardInputMode,
    ns_string,
};
use anyhow::{Context as _, Result, anyhow};
use block2::RcBlock;
#[cfg(any(test, feature = "test-support"))]
use image::RgbaImage;
use open_gpui::{
    AnyWindowHandle, BackgroundExecutor, Bounds, Capslock, CursorStyle, DevicePixels,
    ExternalDragPayload, ExternalPaths, FileDropEvent, ForegroundExecutor, FrameRequestSource,
    KeyDownEvent, Keystroke, Modifiers, ModifiersChangedEvent, MouseButton, MouseMoveEvent,
    MouseUpEvent, Pixels, PlatformAtlas, PlatformDisplay, PlatformExternalDragSession,
    PlatformFrameDeliveryMode, PlatformFrameSignal, PlatformFrameSubmission, PlatformHoveredWindow,
    PlatformInput, PlatformInputCallback, PlatformInputCallbackSlot, PlatformInputHandler,
    PlatformInputHandlerSlot, PlatformNativePointerPhysicalFrame,
    PlatformNativeWindowRetirementOutcome, PlatformPointerCaptureReleaseOutcome,
    PlatformPresentationShutdownOutcome, PlatformShouldCloseCallbackSlot, PlatformWindow,
    PlatformWindowActiveStatusObservation, PlatformWindowActiveStatusSource, PlatformWindowCommand,
    PlatformWindowCommandDispatcher, PlatformWindowCommandOutcome, PlatformWindowDispatch,
    PlatformWindowInteractionQuiescence, PlatformWindowMutationObservation,
    PlatformWindowMutationTerminal, PlatformWindowMutationUnobservedTerminal,
    PlatformWindowPhysicalGeometry, PlatformWindowPresentOutcome, Point,
    PreparedPlatformPointerCaptureRelease, PreparedPlatformPresentationShutdown, PromptButton,
    PromptLevel, RequestFrameOptions, SharedString, Size, SystemWindowTab, WindowActivationPolicy,
    WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowControlArea,
    WindowCreationFacts, WindowId, WindowKind, WindowMutationDomain, WindowMutationRequest,
    WindowParams, WindowPhysicalPlacementRequest, WindowPresentationShutdownTicket,
    WindowVisibility, point, popup::PopupNotSupportedError, px, size,
};

mod active_status;
mod deferred_frame;
mod file_drag;
mod hover;
mod native_close;
mod physical_placement;
mod pointer_button;
mod sheet;
mod simple_fullscreen;
mod visibility;
mod wgpu_surface;

use deferred_frame::MacDeferredFrame;
use file_drag::MacExternalDrag;
use physical_placement::{
    MacNativePointerPhysicalFrameScope, MacNativePointerPhysicalFrameState, MacWindowMutations,
};
use pointer_button::{MacPointerButton, MacPointerInput};
use sheet::MacSheetSession;
use simple_fullscreen::{SimpleFullscreenState, release_simple_fullscreen_presentation_options};
use visibility::MacWindowVisibilityObserver;
use wgpu_surface::AppKitSurfaceHandle;

use core_foundation::base::{CFRelease, CFTypeRef};
use core_foundation_sys::base::CFEqual;
use core_foundation_sys::number::{CFBooleanGetValue, CFBooleanRef};
use core_graphics::display::CGDirectDisplayID;
use ctor::ctor;
use dispatch2::{DispatchQueue, DispatchTime};
use futures::channel::oneshot;
use objc2::{
    AnyThread, MainThreadMarker, MainThreadOnly as _, class, msg_send,
    rc::{Allocated, Retained, autoreleasepool},
    runtime::{AnyClass, AnyObject, AnyProtocol, Bool, ClassBuilder, Sel},
    sel,
};
#[expect(
    deprecated,
    reason = "File-drop decoding and registration require the same property-list path representation"
)]
use objc2_app_kit::NSFilenamesPboardType;
use objc2_app_kit::{
    NSAlert, NSAlertStyle, NSApplication, NSAutoresizingMaskOptions, NSBackingStoreType, NSBeep,
    NSButton, NSColor, NSDragOperation, NSDraggingContext, NSEvent, NSEventModifierFlags,
    NSRequestUserAttentionType, NSScreen, NSTrackingArea, NSTrackingAreaOptions, NSView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindow, NSWindowAnimationBehavior, NSWindowButton, NSWindowCollectionBehavior,
    NSWindowOcclusionState, NSWindowOrderingMode, NSWindowStyleMask, NSWindowTabbingMode,
    NSWindowTitleVisibility,
};
use objc2_core_graphics::CGColor;
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSError, NSInteger, NSKeyedArchiver, NSKeyedUnarchiver,
    NSNotFound, NSNumber, NSOperatingSystemVersion, NSPoint, NSProcessInfo, NSRect, NSSize,
    NSString, NSUInteger, NSUserDefaults,
};
use open_gpui::scheduler::Instant;
use open_gpui_wgpu::{GpuContext, WgpuRenderer, WgpuSurfaceConfig, WgpuSurfaceShutdownProgress};
use parking_lot::Mutex;
use raw_window_handle as rwh;
use smallvec::SmallVec;
use std::{
    cell::Cell,
    collections::{HashMap, VecDeque},
    ffi::{CStr, c_void},
    mem,
    ops::Range,
    path::PathBuf,
    ptr::{self, NonNull},
    rc::{Rc, Weak as RcWeak},
    sync::{
        Arc, Once, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

const WINDOW_STATE_IVAR: &CStr = c"windowState";

static RESTORES_WORKSPACE_AT_LAUNCH_DEFAULT: Once = Once::new();

static mut WINDOW_CLASS: *const AnyClass = ptr::null();
static mut PANEL_CLASS: *const AnyClass = ptr::null();
static mut VIEW_CLASS: *const AnyClass = ptr::null();
static mut BLURRED_VIEW_CLASS: *const AnyClass = ptr::null();
static mut WINDOW_STATE_ARCHIVER_DELEGATE_CLASS: *const AnyClass = ptr::null();
static mut WINDOW_STATE_UNARCHIVER_CLASS: *const AnyClass = ptr::null();
static NEXT_EMERGENCY_PRESENTATION_SHUTDOWN_GENERATION: AtomicU64 = AtomicU64::new(1);

// WindowLevel const value ref: https://docs.rs/core-graphics2/0.4.1/src/core_graphics2/window_level.rs.html
#[allow(non_upper_case_globals)]
const NSNormalWindowLevel: NSInteger = 0;
#[allow(non_upper_case_globals)]
const NSFloatingWindowLevel: NSInteger = 3;
#[allow(non_upper_case_globals)]
const NSPopUpWindowLevel: NSInteger = 101;
#[derive(PartialEq)]
pub enum UserTabbingPreference {
    Never,
    Always,
    InFullScreen,
}

#[derive(Clone, Default)]
pub(crate) struct MacWindowRegistry(Arc<Mutex<MacWindowRegistryState>>);

#[derive(Default)]
struct MacWindowRegistryState {
    windows: HashMap<WindowId, RcWeak<RegisteredMacWindow>>,
    native_resources: Vec<Weak<()>>,
}

struct RegisteredMacWindow {
    handle: AnyWindowHandle,
    native_window: Retained<AnyObject>,
    closed: Arc<AtomicBool>,
    interaction_quiesced: Arc<AtomicBool>,
}

struct MacWindowRegistration {
    registry: Weak<Mutex<MacWindowRegistryState>>,
    entry: Rc<RegisteredMacWindow>,
}

pub(crate) struct MacTransientOwnerLease {
    registry: Weak<Mutex<MacWindowRegistryState>>,
    entry: Rc<RegisteredMacWindow>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MacTransientOwnerLeaseState {
    Current,
    Retired,
}

enum MacTransientOwnerResolution {
    Current(MacTransientOwnerLease),
    Retired(MacTransientOwnerLease),
    Gone,
    Busy,
}

impl MacWindowRegistry {
    pub(super) fn retain_native_resources(&self) -> Arc<()> {
        let resources = Arc::new(());
        let mut registry = self.0.lock();
        registry
            .native_resources
            .retain(|entry| entry.strong_count() > 0);
        registry.native_resources.push(Arc::downgrade(&resources));
        resources
    }

    pub(crate) fn ensure_windowing_can_change(&self) -> Result<()> {
        let mut registry = self.0.try_lock().ok_or_else(|| {
            anyhow!("macOS window registry is busy while changing windowing mode")
        })?;
        registry
            .native_resources
            .retain(|entry| entry.strong_count() > 0);
        anyhow::ensure!(
            registry.native_resources.is_empty(),
            "cannot change macOS windowing mode while native window resources are retained"
        );
        Ok(())
    }

    fn observe_transient_owner(&self, owner: AnyWindowHandle) -> MacTransientOwnerResolution {
        let entry = {
            let Some(mut registry) = self.0.try_lock() else {
                return MacTransientOwnerResolution::Busy;
            };
            registry
                .windows
                .retain(|_, entry| entry.upgrade().is_some());
            let Some(entry) = registry
                .windows
                .get(&owner.window_id())
                .and_then(RcWeak::upgrade)
            else {
                return MacTransientOwnerResolution::Gone;
            };
            entry
        };
        if entry.handle != owner {
            return MacTransientOwnerResolution::Gone;
        }
        let lease = MacTransientOwnerLease {
            registry: Arc::downgrade(&self.0),
            entry,
        };
        if lease.entry.closed.load(Ordering::Acquire)
            || lease.entry.interaction_quiesced.load(Ordering::Acquire)
        {
            return MacTransientOwnerResolution::Retired(lease);
        }
        match lease.state() {
            MacTransientOwnerLeaseState::Current => MacTransientOwnerResolution::Current(lease),
            MacTransientOwnerLeaseState::Retired => MacTransientOwnerResolution::Retired(lease),
        }
    }

    pub(crate) fn resolve_transient_owner(
        &self,
        owner: AnyWindowHandle,
    ) -> Result<MacTransientOwnerLease> {
        let lease = match self.observe_transient_owner(owner) {
            MacTransientOwnerResolution::Current(lease) => lease,
            MacTransientOwnerResolution::Gone => {
                return Err(anyhow!(
                    "transient owner is not a live macOS platform window"
                ));
            }
            MacTransientOwnerResolution::Retired(_) => {
                return Err(anyhow!("macOS transient owner is already retiring"));
            }
            MacTransientOwnerResolution::Busy => {
                return Err(anyhow!(
                    "macOS window registry is busy while resolving a transient owner"
                ));
            }
        };
        anyhow::ensure!(
            !lease.entry.interaction_quiesced.load(Ordering::Acquire),
            "macOS transient owner is already quiescing"
        );
        Ok(lease)
    }

    fn register(
        &self,
        window: &MacWindow,
        transient_owner: Option<&MacTransientOwnerLease>,
    ) -> Result<MacWindowRegistration> {
        let entry = {
            let window_state = window
                .0
                .try_lock()
                .ok_or_else(|| anyhow!("new macOS window state is busy before registry commit"))?;
            anyhow::ensure!(
                !window_state.is_closed(),
                "cannot register a closed macOS platform window"
            );
            Rc::new(RegisteredMacWindow {
                handle: window_state.handle,
                native_window: unsafe { Retained::retain(window_state.native_window) }
                    .expect("a registered window has a native object"),
                closed: window_state.closed.clone(),
                interaction_quiesced: window_state.interaction_quiesced.clone(),
            })
        };
        let mut registry = self
            .0
            .try_lock()
            .ok_or_else(|| anyhow!("macOS window registry is busy during window commit"))?;
        registry
            .windows
            .retain(|_, entry| entry.upgrade().is_some());
        if let Some(owner) = transient_owner {
            anyhow::ensure!(
                owner
                    .registry
                    .upgrade()
                    .is_some_and(|owner_registry| Arc::ptr_eq(&owner_registry, &self.0))
                    && registry
                        .windows
                        .get(&owner.entry.handle.window_id())
                        .and_then(RcWeak::upgrade)
                        .is_some_and(|current| Rc::ptr_eq(&current, &owner.entry))
                    && !owner.entry.closed.load(Ordering::Acquire)
                    && !owner.entry.interaction_quiesced.load(Ordering::Acquire),
                "macOS transient owner changed before the logical relationship was committed"
            );
        }
        if let Some(existing) = registry.windows.get(&entry.handle.window_id()) {
            anyhow::ensure!(
                existing.upgrade().is_none(),
                "macOS window registry already contains this live window generation"
            );
        }
        registry
            .windows
            .insert(entry.handle.window_id(), Rc::downgrade(&entry));
        if let Some(owner) = transient_owner {
            if owner.entry.closed.load(Ordering::Acquire)
                || owner.entry.interaction_quiesced.load(Ordering::Acquire)
            {
                registry.windows.remove(&entry.handle.window_id());
                return Err(anyhow!(
                    "macOS transient owner retired during logical relationship commit"
                ));
            }
        }
        Ok(MacWindowRegistration {
            registry: Arc::downgrade(&self.0),
            entry,
        })
    }
}

impl Drop for MacWindowRegistration {
    fn drop(&mut self) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        let mut registry = registry.lock();
        if registry
            .windows
            .get(&self.entry.handle.window_id())
            .and_then(RcWeak::upgrade)
            .is_some_and(|entry| Rc::ptr_eq(&entry, &self.entry))
        {
            registry.windows.remove(&self.entry.handle.window_id());
        }
    }
}

impl MacTransientOwnerLease {
    fn handle(&self) -> AnyWindowHandle {
        self.entry.handle
    }

    fn native_window(&self) -> *mut AnyObject {
        Retained::as_ptr(&self.entry.native_window).cast_mut()
    }

    fn state(&self) -> MacTransientOwnerLeaseState {
        if self.entry.closed.load(Ordering::Acquire)
            || self.entry.interaction_quiesced.load(Ordering::Acquire)
        {
            return MacTransientOwnerLeaseState::Retired;
        }
        let Some(registry) = self.registry.upgrade() else {
            return MacTransientOwnerLeaseState::Retired;
        };
        let registry = registry.lock();
        if !registry
            .windows
            .get(&self.entry.handle.window_id())
            .and_then(RcWeak::upgrade)
            .is_some_and(|entry| Rc::ptr_eq(&entry, &self.entry))
        {
            return MacTransientOwnerLeaseState::Retired;
        }
        if self.entry.closed.load(Ordering::Acquire)
            || self.entry.interaction_quiesced.load(Ordering::Acquire)
        {
            MacTransientOwnerLeaseState::Retired
        } else {
            MacTransientOwnerLeaseState::Current
        }
    }

    fn is_current(&self) -> bool {
        self.state() == MacTransientOwnerLeaseState::Current
    }

    fn is_presentable(&self) -> bool {
        if self.entry.closed.load(Ordering::Acquire)
            || self.entry.interaction_quiesced.load(Ordering::Acquire)
        {
            return false;
        }

        let native_window = self.native_window();
        let presentable = unsafe {
            let visible: Bool = msg_send![native_window, isVisible];
            let miniaturized: Bool = msg_send![native_window, isMiniaturized];
            let on_active_space: Bool = msg_send![native_window, isOnActiveSpace];
            visible == Bool::YES && miniaturized == Bool::NO && on_active_space == Bool::YES
        };
        presentable && self.is_current()
    }
}

#[ctor(unsafe)]
unsafe fn build_classes() {
    unsafe {
        WINDOW_CLASS = build_window_class(c"GPUIWindow", class!(NSWindow));
        PANEL_CLASS = build_window_class(c"GPUIPanel", class!(NSPanel));
        VIEW_CLASS = {
            let mut decl = ClassBuilder::new(c"GPUIView", class!(NSView)).unwrap();
            decl.add_ivar::<*mut c_void>(WINDOW_STATE_IVAR);
            decl.add_ivar::<*mut objc2_quartz_core::CAMetalLayer>(wgpu_surface::LAYER_IVAR);
            decl.add_method(sel!(dealloc), dealloc_view as extern "C" fn(_, Sel));

            decl.add_method(
                sel!(performKeyEquivalent:),
                handle_key_equivalent as extern "C" fn(_, Sel, *mut AnyObject) -> Bool,
            );
            decl.add_method(
                sel!(keyDown:),
                handle_key_down as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(keyUp:),
                handle_key_up as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(mouseDown:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(mouseUp:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(rightMouseDown:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(rightMouseUp:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(otherMouseDown:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(otherMouseUp:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(mouseMoved:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(resetCursorRects),
                reset_cursor_rects as extern "C" fn(_, Sel),
            );
            decl.add_method(
                sel!(pressureChangeWithEvent:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(mouseExited:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(magnifyWithEvent:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(mouseDragged:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(rightMouseDragged:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(otherMouseDragged:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(scrollWheel:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(swipeWithEvent:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(flagsChanged:),
                handle_view_event as extern "C" fn(_, Sel, *mut AnyObject),
            );

            decl.add_method(
                sel!(makeBackingLayer),
                wgpu_surface::make_backing_layer as extern "C" fn(_, Sel) -> *mut AnyObject,
            );

            decl.add_protocol(AnyProtocol::get(c"CALayerDelegate").unwrap());
            decl.add_method(
                sel!(viewDidChangeBackingProperties),
                view_did_change_backing_properties as extern "C" fn(_, Sel),
            );
            decl.add_method(
                sel!(setFrameSize:),
                set_frame_size as extern "C" fn(_, Sel, NSSize),
            );
            decl.add_method(
                sel!(displayLayer:),
                display_layer as extern "C" fn(_, Sel, *mut AnyObject),
            );

            decl.add_protocol(AnyProtocol::get(c"NSTextInputClient").unwrap());
            decl.add_method(
                sel!(validAttributesForMarkedText),
                valid_attributes_for_marked_text as extern "C" fn(_, Sel) -> *mut AnyObject,
            );
            decl.add_method(
                sel!(hasMarkedText),
                has_marked_text as extern "C" fn(_, Sel) -> Bool,
            );
            decl.add_method(
                sel!(markedRange),
                marked_range as extern "C" fn(_, Sel) -> NSRange,
            );
            decl.add_method(
                sel!(selectedRange),
                selected_range as extern "C" fn(_, Sel) -> NSRange,
            );
            decl.add_method(
                sel!(firstRectForCharacterRange:actualRange:),
                first_rect_for_character_range
                    as extern "C" fn(_, Sel, NSRange, *mut NSRange) -> NSRect,
            );
            decl.add_method(
                sel!(insertText:replacementRange:),
                insert_text as extern "C" fn(_, Sel, *mut AnyObject, NSRange),
            );
            decl.add_method(
                sel!(setMarkedText:selectedRange:replacementRange:),
                set_marked_text as extern "C" fn(_, Sel, *mut AnyObject, NSRange, NSRange),
            );
            decl.add_method(sel!(unmarkText), unmark_text as extern "C" fn(_, Sel));
            decl.add_method(
                sel!(attributedSubstringForProposedRange:actualRange:),
                attributed_substring_for_proposed_range
                    as extern "C" fn(_, Sel, NSRange, *mut NSRange) -> *mut AnyObject,
            );
            decl.add_method(
                sel!(viewDidChangeEffectiveAppearance),
                view_did_change_effective_appearance as extern "C" fn(_, Sel),
            );

            // Suppress beep on keystrokes with modifier keys.
            decl.add_method(
                sel!(doCommandBySelector:),
                do_command_by_selector as extern "C" fn(_, Sel, Sel),
            );

            decl.add_method(
                sel!(acceptsFirstMouse:),
                accepts_first_mouse as extern "C" fn(_, Sel, *mut AnyObject) -> Bool,
            );

            decl.add_method(
                sel!(_opaqueRectForWindowMoveWhenInTitlebar),
                opaque_rect_for_window_move_when_in_titlebar as extern "C" fn(_, Sel) -> NSRect,
            );

            decl.add_method(
                sel!(characterIndexForPoint:),
                character_index_for_point as extern "C" fn(_, Sel, NSPoint) -> NSUInteger,
            );
            decl.register()
        };
        BLURRED_VIEW_CLASS = {
            let mut decl = ClassBuilder::new(c"BlurredView", class!(NSVisualEffectView)).unwrap();
            decl.add_method(
                sel!(initWithFrame:),
                blurred_view_init_with_frame as extern "C" fn(_, Sel, NSRect) -> *mut AnyObject,
            );
            decl.add_method(
                sel!(updateLayer),
                blurred_view_update_layer as extern "C" fn(_, Sel),
            );
            decl.register()
        };
        WINDOW_STATE_ARCHIVER_DELEGATE_CLASS = {
            let mut decl =
                ClassBuilder::new(c"GPUIWindowStateArchiverDelegate", objc2::class!(NSObject))
                    .unwrap();
            decl.add_method(
                objc2::sel!(archiver:willEncodeObject:),
                window_state_archiver_will_encode_object
                    as extern "C" fn(_, Sel, *mut AnyObject, *mut AnyObject) -> *mut AnyObject,
            );
            decl.register()
        };
        WINDOW_STATE_UNARCHIVER_CLASS = {
            let mut decl = ClassBuilder::new(
                c"GPUIWindowStateKeyedUnarchiver",
                objc2::class!(NSKeyedUnarchiver),
            )
            .unwrap();
            decl.add_method(
                objc2::sel!(_windowRestorationOptions),
                window_state_unarchiver_restoration_options
                    as extern "C" fn(_, Sel) -> *mut AnyObject,
            );
            decl.register()
        };
    }
}

// NSKeyedArchiverDelegate callback that skips objects which don't adopt `NSSecureCoding`
// (the window itself and its NSView hierarchy), so encoding the window's restorable state
// succeeds. AppKit still encodes the window frame and its persistent window-management
// identifier, which is what the Space restoration on relaunch keys off.
extern "C" fn window_state_archiver_will_encode_object(
    _this: &AnyObject,
    _sel: Sel,
    _archiver: *mut AnyObject,
    object: *mut AnyObject,
) -> *mut AnyObject {
    // SAFETY: `object` is whatever AppKit hands the delegate during archiving; we only send it
    // `isKindOfClass:` with valid class arguments, which is safe for any Objective-C object.
    unsafe {
        if object.is_null() {
            return object;
        }
        let is_view: Bool = objc2::msg_send![object, isKindOfClass: objc2::class!(NSView)];
        let is_window: Bool = objc2::msg_send![object, isKindOfClass: objc2::class!(NSWindow)];
        if is_view == Bool::YES || is_window == Bool::YES {
            ptr::null_mut()
        } else {
            object
        }
    }
}

// Override of the private `_windowRestorationOptions` on our NSKeyedUnarchiver subclass.
// Returning a default-initialized `NSWindowRestorationOptions` tells AppKit to restore the
// window to its original Space. This is the macOS 15+ path (FB15644170: the
// `NSWindowRestoresWorkspaceAtLaunch` user default no longer works there).
extern "C" fn window_state_unarchiver_restoration_options(
    _this: &AnyObject,
    _sel: Sel,
) -> *mut AnyObject {
    if !is_macos_version_at_least(NSOperatingSystemVersion {
        majorVersion: 15,
        minorVersion: 0,
        patchVersion: 0,
    }) {
        return ptr::null_mut();
    }
    // SAFETY: we look the class up by name and only send it `alloc`/`init`/`autorelease`, all of
    // which have the standard `-> id` signature. Returning `nil` when the class is absent is valid.
    unsafe {
        match AnyClass::get(c"NSWindowRestorationOptions") {
            Some(class) => {
                let options: *mut AnyObject = objc2::msg_send![class, alloc];
                let options: *mut AnyObject = objc2::msg_send![options, init];
                objc2::msg_send![options, autorelease]
            }
            None => ptr::null_mut(),
        }
    }
}

pub(crate) fn convert_mouse_position(position: NSPoint, window_height: Pixels) -> Point<Pixels> {
    point(
        px(position.x as f32),
        // macOS screen coordinates are relative to bottom left
        window_height - px(position.y as f32),
    )
}

unsafe fn set_native_window_cursor_style(native_window: *mut AnyObject, style: CursorStyle) {
    unsafe {
        let window_state = get_window_state(&*native_window);
        let mut window_state = window_state.lock();
        if window_state.cursor_style != style {
            window_state.cursor_style = style;
            let _: () = msg_send![
                window_state.native_window,
                invalidateCursorRectsForView: window_state.native_view.as_ptr()
            ];
        }
    }
}

/// Returns every visible application window in native front-to-back order, including panels.
///
/// The returned Objective-C objects are not retained. They must only be used synchronously on the
/// AppKit main thread.
unsafe fn visible_app_windows_front_to_back() -> Vec<*mut AnyObject> {
    let Some(marker) = crate::macos::main_thread_marker() else {
        return Vec::new();
    };
    unsafe {
        let app = NSApplication::sharedApplication(marker);
        let windows: *mut AnyObject = msg_send![&*app, windows];
        let count: NSUInteger = msg_send![windows, count];
        let mut ordered_windows = Vec::with_capacity(count as usize);

        for index in 0..count {
            let window: *mut AnyObject = msg_send![windows, objectAtIndex: index];
            let visible: Bool = msg_send![window, isVisible];
            let miniaturized: Bool = msg_send![window, isMiniaturized];
            let on_active_space: Bool = msg_send![window, isOnActiveSpace];
            if visible == Bool::YES && miniaturized == Bool::NO && on_active_space == Bool::YES {
                // NSApplication.orderedWindows excludes panels. orderedIndex covers every visible
                // application window, including policy-backed GPUI NSPanel instances.
                let ordered_index: NSInteger = msg_send![window, orderedIndex];
                ordered_windows.push((ordered_index, window));
            }
        }

        ordered_windows.sort_unstable_by_key(|(ordered_index, _)| *ordered_index);
        ordered_windows
            .into_iter()
            .map(|(_, window)| window)
            .collect()
    }
}

unsafe fn build_window_class(name: &CStr, superclass: &AnyClass) -> *const AnyClass {
    unsafe {
        let mut decl = ClassBuilder::new(name, superclass).unwrap();
        decl.add_ivar::<*mut c_void>(WINDOW_STATE_IVAR);
        decl.add_ivar::<*mut c_void>(native_close::OWNER_IVAR);
        decl.add_method(sel!(dealloc), dealloc_window as extern "C" fn(_, Sel));

        decl.add_method(
            sel!(canBecomeMainWindow),
            can_become_active_window as extern "C" fn(_, Sel) -> Bool,
        );
        decl.add_method(
            sel!(canBecomeKeyWindow),
            can_become_active_window as extern "C" fn(_, Sel) -> Bool,
        );
        decl.add_method(
            sel!(windowDidResize:),
            window_did_resize as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidChangeOcclusionState:),
            window_did_change_occlusion_state as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowWillEnterFullScreen:),
            window_will_enter_fullscreen as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowWillExitFullScreen:),
            window_will_exit_fullscreen as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidEnterFullScreen:),
            window_fullscreen_transition_did_finish as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidExitFullScreen:),
            window_fullscreen_transition_did_finish as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidFailToEnterFullScreen:),
            window_fullscreen_transition_did_finish as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidFailToExitFullScreen:),
            window_fullscreen_transition_did_finish as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidMiniaturize:),
            window_state_did_change as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidDeminiaturize:),
            window_state_did_change as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidMove:),
            window_did_move as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidChangeScreen:),
            window_did_change_screen as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidBecomeKey:),
            window_did_change_key_status as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowDidResignKey:),
            window_did_change_key_status as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(windowShouldClose:),
            window_should_close as extern "C" fn(_, Sel, *mut AnyObject) -> Bool,
        );

        decl.add_method(sel!(close), close_window as extern "C" fn(_, Sel));

        decl.add_method(
            sel!(draggingEntered:),
            dragging_entered as extern "C" fn(_, Sel, *mut AnyObject) -> NSDragOperation,
        );
        decl.add_method(
            sel!(draggingUpdated:),
            dragging_updated as extern "C" fn(_, Sel, *mut AnyObject) -> NSDragOperation,
        );
        decl.add_method(
            sel!(draggingExited:),
            dragging_exited as extern "C" fn(_, Sel, *mut AnyObject),
        );
        decl.add_method(
            sel!(performDragOperation:),
            perform_drag_operation as extern "C" fn(_, Sel, *mut AnyObject) -> Bool,
        );
        decl.add_method(
            sel!(concludeDragOperation:),
            conclude_drag_operation as extern "C" fn(_, Sel, *mut AnyObject),
        );

        decl.add_protocol(AnyProtocol::get(c"NSDraggingSource").unwrap());
        decl.add_method(
            sel!(draggingSession:sourceOperationMaskForDraggingContext:),
            file_drag::dragging_session_source_operation_mask
                as extern "C" fn(_, Sel, *mut AnyObject, NSDraggingContext) -> NSDragOperation,
        );
        decl.add_method(
            sel!(draggingSession:willBeginAtPoint:),
            file_drag::dragging_session_will_begin
                as extern "C" fn(_, Sel, *mut AnyObject, NSPoint),
        );
        decl.add_method(
            sel!(draggingSession:endedAtPoint:operation:),
            file_drag::dragging_session_ended
                as extern "C" fn(_, Sel, *mut AnyObject, NSPoint, NSDragOperation),
        );

        decl.add_method(
            sel!(addTitlebarAccessoryViewController:),
            add_titlebar_accessory_view_controller as extern "C" fn(_, Sel, *mut AnyObject),
        );

        decl.add_method(
            sel!(moveTabToNewWindow:),
            move_tab_to_new_window as extern "C" fn(_, Sel, *mut AnyObject),
        );

        decl.add_method(
            sel!(mergeAllWindows:),
            merge_all_windows as extern "C" fn(_, Sel, *mut AnyObject),
        );

        decl.add_method(
            sel!(selectNextTab:),
            select_next_tab as extern "C" fn(_, Sel, *mut AnyObject),
        );

        decl.add_method(
            sel!(selectPreviousTab:),
            select_previous_tab as extern "C" fn(_, Sel, *mut AnyObject),
        );

        decl.add_method(
            sel!(toggleTabBar:),
            toggle_tab_bar as extern "C" fn(_, Sel, *mut AnyObject),
        );

        decl.register()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacWindowCreationState {
    Windowed,
    Maximized,
    Fullscreen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MacInitialPresentation {
    show: bool,
    dialog: bool,
    allows_automatic_window_tabbing: bool,
    state: MacWindowCreationState,
    mapped: bool,
    completed: bool,
}

impl MacInitialPresentation {
    fn should_apply_automatic_tabbing(self) -> bool {
        self.allows_automatic_window_tabbing
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MacWindowCreationProjection {
    bounds: Bounds<Pixels>,
    state: MacWindowCreationState,
    restore_bounds: Bounds<Pixels>,
    accepts_pointer_input: bool,
    focus_on_appearing: bool,
    activation_policy: WindowActivationPolicy,
    topmost: bool,
    taskbar_visible: bool,
}

fn macos_click_can_activate(policy: WindowActivationPolicy) -> bool {
    policy.focus_on_click
}

fn global_client_bounds_to_appkit_content_rect(
    bounds: Bounds<Pixels>,
    screen_frame: NSRect,
    display_bounds: Bounds<Pixels>,
) -> NSRect {
    let relative_x = (bounds.origin.x - display_bounds.origin.x).as_f32() as f64;
    let relative_y = (bounds.origin.y - display_bounds.origin.y).as_f32() as f64;
    let content_top =
        screen_frame.origin.y + display_bounds.size.height.as_f32() as f64 - relative_y;
    NSRect::new(
        NSPoint::new(
            screen_frame.origin.x + relative_x,
            content_top - bounds.size.height.as_f32() as f64,
        ),
        NSSize::new(
            bounds.size.width.as_f32() as f64,
            bounds.size.height.as_f32() as f64,
        ),
    )
}

fn appkit_content_rect_to_global_client_bounds(
    content_rect: NSRect,
    screen_frame: NSRect,
    display_bounds: Bounds<Pixels>,
) -> Bounds<Pixels> {
    let relative_x = content_rect.origin.x - screen_frame.origin.x;
    let relative_y = screen_frame.origin.y + display_bounds.size.height.as_f32() as f64
        - content_rect.origin.y
        - content_rect.size.height;
    Bounds::new(
        point(
            display_bounds.origin.x + px(relative_x as f32),
            display_bounds.origin.y + px(relative_y as f32),
        ),
        size(
            px(content_rect.size.width as f32),
            px(content_rect.size.height as f32),
        ),
    )
}

fn native_rect_is_valid(rect: NSRect) -> bool {
    rect.origin.x.is_finite()
        && rect.origin.y.is_finite()
        && rect.size.width.is_finite()
        && rect.size.height.is_finite()
        && rect.size.width >= 0.0
        && rect.size.height >= 0.0
}

fn client_bounds_are_valid(bounds: Bounds<Pixels>) -> bool {
    let values = [
        bounds.origin.x.as_f32(),
        bounds.origin.y.as_f32(),
        bounds.size.width.as_f32(),
        bounds.size.height.as_f32(),
    ];
    values.into_iter().all(f32::is_finite)
        && bounds.size.width >= px(0.0)
        && bounds.size.height >= px(0.0)
}

fn native_scale_matches(actual: f64, expected: f32) -> bool {
    actual.is_finite() && actual > 0.0 && actual as f32 == expected
}

fn backing_scale_matches(logical: NSRect, backing: NSRect, expected: f32) -> bool {
    if logical.size.width <= 0.0 || logical.size.height <= 0.0 {
        return false;
    }
    native_scale_matches(backing.size.width / logical.size.width, expected)
        && native_scale_matches(backing.size.height / logical.size.height, expected)
}

fn commit_stable_native_observation<T: Copy + PartialEq>(
    committed: &mut Option<T>,
    first: Option<T>,
    second: Option<T>,
) -> bool {
    let (Some(first), Some(second)) = (first, second) else {
        return false;
    };
    if first != second {
        return false;
    }
    *committed = Some(second);
    true
}

impl MacWindowCreationProjection {
    fn new(
        window_bounds: WindowBounds,
        kind: &WindowKind,
        accepts_pointer_input: bool,
        focus_on_appearing: bool,
        activation_policy: WindowActivationPolicy,
    ) -> Self {
        let state = if macos_supports_toplevel_creation_state(kind) {
            match window_bounds {
                WindowBounds::Windowed(_) => MacWindowCreationState::Windowed,
                WindowBounds::Maximized(_) => MacWindowCreationState::Maximized,
                WindowBounds::Fullscreen(_) => MacWindowCreationState::Fullscreen,
            }
        } else {
            MacWindowCreationState::Windowed
        };

        Self {
            bounds: window_bounds.get_bounds(),
            state,
            restore_bounds: window_bounds.get_bounds(),
            accepts_pointer_input,
            focus_on_appearing: match kind {
                WindowKind::Normal | WindowKind::Floating => focus_on_appearing,
                WindowKind::PopUp | WindowKind::AnchoredPopup(_) => false,
                WindowKind::Dialog => true,
            },
            activation_policy: match kind {
                WindowKind::Normal | WindowKind::Floating => activation_policy,
                WindowKind::PopUp | WindowKind::AnchoredPopup(_) => WindowActivationPolicy {
                    accepts_activation: false,
                    focus_on_click: false,
                },
                WindowKind::Dialog => WindowActivationPolicy::default(),
            },
            topmost: matches!(kind, WindowKind::PopUp | WindowKind::Floating),
            taskbar_visible: matches!(kind, WindowKind::Normal),
        }
    }

    fn requires_nonactivating_panel(self) -> bool {
        !self.activation_policy.focus_on_click
    }

    fn becomes_key_only_if_needed(self) -> bool {
        !self.activation_policy.focus_on_click
    }

    fn panel_hides_on_deactivate(self) -> bool {
        !self.taskbar_visible
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MacWindowBackgroundProjection {
    appearance: WindowBackgroundAppearance,
    native_opaque: bool,
    renderer_transparent: bool,
    background_alpha: f64,
    blur_enabled: bool,
}

impl MacWindowBackgroundProjection {
    fn new(requested: WindowBackgroundAppearance) -> Self {
        let appearance = match requested {
            WindowBackgroundAppearance::MicaBackdrop
            | WindowBackgroundAppearance::MicaAltBackdrop => {
                WindowBackgroundAppearance::Transparent
            }
            appearance => appearance,
        };
        let native_opaque = appearance == WindowBackgroundAppearance::Opaque;
        Self {
            appearance,
            native_opaque,
            renderer_transparent: !native_opaque,
            background_alpha: if native_opaque { 1.0 } else { 0.0001 },
            blur_enabled: appearance == WindowBackgroundAppearance::Blurred,
        }
    }
}

pub(crate) fn macos_supports_toplevel_creation_state(kind: &WindowKind) -> bool {
    matches!(kind, WindowKind::Normal | WindowKind::Floating)
}

pub(crate) fn macos_supports_focus_on_appearing(kind: &WindowKind) -> bool {
    matches!(kind, WindowKind::Normal | WindowKind::Floating)
}

pub(crate) fn validate_macos_window_kind(kind: &WindowKind) -> Result<()> {
    if matches!(kind, WindowKind::AnchoredPopup(_)) {
        return Err(PopupNotSupportedError.into());
    }
    Ok(())
}

struct MacPresentationShutdownAuthority {
    window_id: WindowId,
    ticket: Option<WindowPresentationShutdownTicket>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MacRendererGeometry {
    content_size: Size<Pixels>,
    scale_factor: f32,
}

impl MacRendererGeometry {
    fn with_content_size(self, content_size: Size<Pixels>) -> Self {
        Self {
            content_size,
            ..self
        }
    }

    fn differs_from(self, previous: Self) -> bool {
        self != previous
    }
}

fn renderer_geometry_for_frame_size(
    current: MacRendererGeometry,
    content_size: Size<Pixels>,
) -> MacRendererGeometry {
    current.with_content_size(content_size)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacFullscreenTransition {
    Entering,
    Exiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacFullscreenTransitionTerminal {
    Entered,
    Exited,
    FailedToEnter,
    FailedToExit,
}

impl MacFullscreenTransitionTerminal {
    fn expected_transition(self) -> MacFullscreenTransition {
        match self {
            Self::Entered | Self::FailedToEnter => MacFullscreenTransition::Entering,
            Self::Exited | Self::FailedToExit => MacFullscreenTransition::Exiting,
        }
    }

    fn is_fullscreen(self) -> bool {
        matches!(self, Self::Entered | Self::FailedToExit)
    }

    fn finish(self, transition: &mut Option<MacFullscreenTransition>) -> bool {
        if *transition != Some(self.expected_transition()) {
            return false;
        }
        *transition = None;
        true
    }

    fn titlebar_appears_transparent(self, requested_transparent: bool) -> bool {
        requested_transparent && !self.is_fullscreen()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacWindowActiveEvent {
    BecameKey,
    ResignedKey,
}

impl MacWindowActiveEvent {
    fn is_active(self) -> bool {
        matches!(self, Self::BecameKey)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MacWindowStateExpectation {
    is_minimized: bool,
    is_maximized: bool,
}

impl MacWindowStateExpectation {
    fn new(is_minimized: bool, is_maximized: bool) -> Self {
        Self {
            is_minimized,
            is_maximized,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacWindowStateEventSource {
    Resized,
    Miniaturized,
    Deminiaturized,
}

impl MacWindowStateEventSource {
    fn expected_state(self, native: MacWindowStateExpectation) -> MacWindowStateExpectation {
        match self {
            Self::Resized => native,
            Self::Miniaturized => MacWindowStateExpectation::new(true, native.is_maximized),
            Self::Deminiaturized => MacWindowStateExpectation::new(false, native.is_maximized),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MacWindowStateEvent {
    source: MacWindowStateEventSource,
    expected: MacWindowStateExpectation,
}

impl MacWindowStateEvent {
    fn new(source: MacWindowStateEventSource, expected: MacWindowStateExpectation) -> Self {
        Self { source, expected }
    }

    fn is_coalescible_resize_with(self, other: Self) -> bool {
        self.source == MacWindowStateEventSource::Resized
            && other.source == MacWindowStateEventSource::Resized
            && self.expected == other.expected
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacWindowObservationEvent {
    Active(MacWindowActiveEvent),
    Fullscreen(MacFullscreenTransitionTerminal),
    Moved,
    State(MacWindowStateEvent),
    Mutation {
        domain: WindowMutationDomain,
        generation: u64,
        terminal: PlatformWindowMutationTerminal,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MacWindowPendingObservationEvent<O = MacWindowNativeObservation> {
    kind: MacWindowObservationEvent,
    observation: Option<O>,
    signal_at: Option<Instant>,
    active_generation: Option<u64>,
    active_source: Option<PlatformWindowActiveStatusSource>,
}

impl<O> MacWindowPendingObservationEvent<O> {
    fn observed(kind: MacWindowObservationEvent, observation: O) -> Self {
        Self {
            kind,
            observation: Some(observation),
            signal_at: None,
            active_generation: None,
            active_source: None,
        }
    }

    fn unobserved(kind: MacWindowObservationEvent) -> Self {
        Self {
            kind,
            observation: None,
            signal_at: None,
            active_generation: None,
            active_source: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct MacWindowPendingObservationEvents<O = MacWindowNativeObservation> {
    events: SmallVec<[MacWindowPendingObservationEvent<O>; 4]>,
}

impl<O> Default for MacWindowPendingObservationEvents<O> {
    fn default() -> Self {
        Self {
            events: SmallVec::new(),
        }
    }
}

impl<O> MacWindowPendingObservationEvents<O> {
    fn record(&mut self, event: MacWindowPendingObservationEvent<O>) {
        // An unresolved fullscreen terminal has no historical fact to expose. Retain only its
        // latest native terminal instead of replaying the final observation multiple times.
        if matches!(event.kind, MacWindowObservationEvent::Fullscreen(_)) {
            self.events.retain(|pending| {
                !matches!(pending.kind, MacWindowObservationEvent::Fullscreen(_))
                    || pending.observation.is_some()
            });
        }

        if let Some(last) = self.events.last_mut() {
            let coalesces_move = matches!(event.kind, MacWindowObservationEvent::Moved)
                && matches!(last.kind, MacWindowObservationEvent::Moved);
            let coalesces_resize = match (last.kind, event.kind) {
                (
                    MacWindowObservationEvent::State(previous),
                    MacWindowObservationEvent::State(current),
                ) => previous.is_coalescible_resize_with(current),
                _ => false,
            };
            if coalesces_move || coalesces_resize {
                if event.observation.is_some() || last.observation.is_none() {
                    *last = event;
                }
                return;
            }
        }

        self.events.push(event);
    }

    #[cfg(test)]
    fn fullscreen_terminal_count(&self) -> usize {
        self.events
            .iter()
            .filter(|event| matches!(event.kind, MacWindowObservationEvent::Fullscreen(_)))
            .count()
    }

    #[cfg(test)]
    fn has_window_state_event(&self) -> bool {
        self.events
            .iter()
            .any(|event| matches!(event.kind, MacWindowObservationEvent::State(_)))
    }

    #[cfg(test)]
    fn has_moved_event(&self) -> bool {
        self.events
            .iter()
            .any(|event| matches!(event.kind, MacWindowObservationEvent::Moved))
    }

    fn last_active_event_index(&self) -> Option<usize> {
        self.events
            .iter()
            .rposition(|event| matches!(event.kind, MacWindowObservationEvent::Active(_)))
    }
}

#[derive(Debug)]
struct MacWindowSerialEffectDrain<T> {
    pending: VecDeque<T>,
    owner: MacWindowSerialEffectDrainOwner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacWindowSerialEffectDrainOwner {
    Idle,
    Draining,
}

impl<T> Default for MacWindowSerialEffectDrain<T> {
    fn default() -> Self {
        Self {
            pending: VecDeque::new(),
            owner: MacWindowSerialEffectDrainOwner::Idle,
        }
    }
}

impl<T> MacWindowSerialEffectDrain<T> {
    fn enqueue(&mut self, effect: T) -> bool {
        // The current drain retains ownership across callbacks. Reentrant commits append only.
        self.pending.push_back(effect);
        match self.owner {
            MacWindowSerialEffectDrainOwner::Idle => {
                self.owner = MacWindowSerialEffectDrainOwner::Draining;
                true
            }
            MacWindowSerialEffectDrainOwner::Draining => false,
        }
    }

    fn pop_next(&mut self) -> Option<T> {
        if self.owner != MacWindowSerialEffectDrainOwner::Draining {
            return None;
        }
        let next = self.pending.pop_front();
        if next.is_none() {
            self.owner = MacWindowSerialEffectDrainOwner::Idle;
        }
        next
    }

    fn cancel(&mut self) {
        self.pending.clear();
        self.owner = MacWindowSerialEffectDrainOwner::Idle;
    }
}

#[derive(Default)]
struct MacWindowCallbackPanicBoundary {
    first_panic: Option<Box<dyn std::any::Any + Send>>,
}

impl MacWindowCallbackPanicBoundary {
    fn deliver(&mut self, effect: impl FnOnce()) {
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(effect)) {
            self.retain(panic);
        }
    }

    fn retain(&mut self, panic: Box<dyn std::any::Any + Send>) {
        if self.first_panic.is_none() {
            self.first_panic = Some(panic);
        } else {
            // Panic payloads are arbitrary user values whose destructor may also panic. Only the
            // first payload is retained for boundary reporting; later payloads must not be dropped.
            mem::forget(panic);
        }
    }

    fn into_first_panic(self) -> Option<Box<dyn std::any::Any + Send>> {
        self.first_panic
    }

    fn isolate_at_native_boundary(self, context: &str) {
        let Some(panic) = self.into_first_panic() else {
            return;
        };
        // An arbitrary panic payload may itself panic from Drop. Keep it from unwinding through
        // the Objective-C or dispatch ABI after all recoverable effects have been delivered.
        mem::forget(panic);
        log::error!("isolated a panic from {context} at the native callback boundary");
    }
}

const MAC_WINDOW_OBSERVATION_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_millis(16),
    Duration::from_millis(64),
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

// Owns the one window-level observation obligation. A newer topology generation supersedes the
// in-flight job epoch while retaining typed native events for the eventual complete-fact commit.
#[derive(Clone, Debug, Default, PartialEq)]
struct MacWindowObservationCommitCoordinator {
    target_generation: Option<u64>,
    job_epoch: u64,
    job_scheduled: bool,
    retry_attempt: usize,
    pending_events: MacWindowPendingObservationEvents,
}

impl MacWindowObservationCommitCoordinator {
    fn request(
        &mut self,
        target_generation: u64,
        event: Option<MacWindowPendingObservationEvent>,
    ) -> Option<u64> {
        if let Some(event) = event {
            self.pending_events.record(event);
        }

        let target_was_replaced = self
            .target_generation
            .is_none_or(|current| target_generation > current);
        if target_was_replaced {
            self.target_generation = Some(target_generation);
            self.retry_attempt = 0;
            return Some(self.start_job());
        }

        if self.job_scheduled {
            None
        } else {
            Some(self.start_job())
        }
    }

    fn start_job(&mut self) -> u64 {
        self.job_epoch = self.job_epoch.wrapping_add(1);
        self.job_scheduled = true;
        self.job_epoch
    }

    fn target_for_job(&self, job_epoch: u64) -> Option<u64> {
        if self.job_scheduled && self.job_epoch == job_epoch {
            self.target_generation
        } else {
            None
        }
    }

    fn pause(&mut self, job_epoch: u64) {
        if self.job_scheduled && self.job_epoch == job_epoch {
            self.job_scheduled = false;
        }
    }

    fn retry_delay(&mut self, job_epoch: u64) -> Option<Duration> {
        self.target_for_job(job_epoch)?;
        let index = self
            .retry_attempt
            .min(MAC_WINDOW_OBSERVATION_RETRY_DELAYS.len() - 1);
        let delay = MAC_WINDOW_OBSERVATION_RETRY_DELAYS[index];
        self.retry_attempt = self.retry_attempt.saturating_add(1);
        Some(delay)
    }

    fn commit(
        &mut self,
        job_epoch: u64,
        observed_generation: u64,
    ) -> Option<MacWindowPendingObservationEvents> {
        let target_generation = self.target_for_job(job_epoch)?;
        if observed_generation < target_generation {
            return None;
        }

        self.target_generation = None;
        self.job_scheduled = false;
        self.retry_attempt = 0;
        Some(mem::take(&mut self.pending_events))
    }

    fn cancel(&mut self) {
        self.target_generation = None;
        self.job_epoch = self.job_epoch.wrapping_add(1);
        self.job_scheduled = false;
        self.retry_attempt = 0;
        self.pending_events = MacWindowPendingObservationEvents::default();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MacWindowNativeObservation {
    topology_generation: u64,
    bounds: Bounds<Pixels>,
    native_outer_rect: NSRect,
    native_client_rect: NSRect,
    physical_geometry: Option<PlatformWindowPhysicalGeometry>,
    display: MacDisplay,
    accepts_pointer_input: bool,
    is_minimized: bool,
    is_maximized: bool,
    is_fullscreen: bool,
    simple_fullscreen_restore_bounds: Option<Bounds<Pixels>>,
    is_active: bool,
    style_mask: NSUInteger,
    titlebar_appears_transparent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacWindowNativeObservationRefreshFailure {
    AwaitTopologyPublication,
    AwaitFullscreenTerminal,
    UnstableNativeSample,
}

impl MacWindowNativeObservation {
    fn renderer_geometry(self) -> MacRendererGeometry {
        MacRendererGeometry {
            content_size: self.bounds.size,
            scale_factor: self.display.scale_factor(),
        }
    }

    fn state_expectation(self) -> MacWindowStateExpectation {
        MacWindowStateExpectation::new(self.is_minimized, self.is_maximized)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MacWindowObservationEffectEvent {
    kind: MacWindowObservationEvent,
    is_latest_active: bool,
    signal_at: Option<Instant>,
    active_generation: Option<u64>,
    active_source: Option<PlatformWindowActiveStatusSource>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MacWindowObservationEffectBatch<O = MacWindowNativeObservation> {
    observation: O,
    event: Option<MacWindowObservationEffectEvent>,
}

impl<O: Copy + PartialEq> MacWindowPendingObservationEvents<O> {
    fn into_effect_batches(
        self,
        final_observation: O,
    ) -> SmallVec<[MacWindowObservationEffectBatch<O>; 4]> {
        // Replay each event-bound complete fact in native order, then converge to the newest exact
        // topology fact. Unobserved events use that final fact and are subject to their typed
        // fallback semantics (notably latest-wins fullscreen terminals).
        let last_active_event_index = self.last_active_event_index();
        let mut batches: SmallVec<[MacWindowObservationEffectBatch<O>; 4]> =
            SmallVec::with_capacity(self.events.len() + 1);
        for (event_index, event) in self.events.into_iter().enumerate() {
            batches.push(MacWindowObservationEffectBatch {
                observation: event.observation.unwrap_or(final_observation),
                event: Some(MacWindowObservationEffectEvent {
                    kind: event.kind,
                    is_latest_active: Some(event_index) == last_active_event_index,
                    signal_at: event.signal_at,
                    active_generation: event.active_generation,
                    active_source: event.active_source,
                }),
            });
        }
        if batches
            .last()
            .is_none_or(|batch| batch.observation != final_observation)
        {
            batches.push(MacWindowObservationEffectBatch {
                observation: final_observation,
                event: None,
            });
        }
        batches
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MacWindowNativeObservationChanges {
    renderer_geometry_changed: bool,
    moved: bool,
    display_changed: bool,
    minimized_or_maximized_changed: bool,
    state_changed: bool,
}

fn moved_or_display_facts_changed<D: PartialEq>(
    previous_origin: Point<Pixels>,
    previous_display: &D,
    current_origin: Point<Pixels>,
    current_display: &D,
) -> bool {
    previous_origin != current_origin || previous_display != current_display
}

impl MacWindowNativeObservationChanges {
    fn between(
        previous: Option<MacWindowNativeObservation>,
        current: MacWindowNativeObservation,
    ) -> Self {
        // AppKit can report backing changes while attaching the native view, before open() has
        // published an initial observation. The first complete fact establishes the baseline.
        let Some(previous) = previous else {
            return Self::default();
        };
        let minimized_or_maximized_changed = previous.is_minimized != current.is_minimized
            || previous.is_maximized != current.is_maximized;
        Self {
            renderer_geometry_changed: current
                .renderer_geometry()
                .differs_from(previous.renderer_geometry()),
            moved: moved_or_display_facts_changed(
                previous.bounds.origin,
                &previous.display,
                current.bounds.origin,
                &current.display,
            ),
            display_changed: previous.display.id() != current.display.id(),
            minimized_or_maximized_changed,
            state_changed: minimized_or_maximized_changed
                || previous.is_fullscreen != current.is_fullscreen
                || previous.simple_fullscreen_restore_bounds
                    != current.simple_fullscreen_restore_bounds
                || previous.accepts_pointer_input != current.accepts_pointer_input
                || previous.physical_geometry != current.physical_geometry
                || previous.style_mask != current.style_mask
                || previous.titlebar_appears_transparent != current.titlebar_appears_transparent,
        }
    }
}

impl MacPresentationShutdownAuthority {
    fn new(window_id: WindowId) -> Self {
        Self {
            window_id,
            ticket: None,
        }
    }

    fn claim(
        &mut self,
        candidate: WindowPresentationShutdownTicket,
    ) -> Option<WindowPresentationShutdownTicket> {
        if candidate.snapshot().window_id() != self.window_id {
            return None;
        }
        if let Some(current) = self.ticket.as_ref() {
            return Some(current.clone());
        }
        self.ticket = Some(candidate.clone());
        Some(candidate)
    }

    fn ticket(&mut self) -> WindowPresentationShutdownTicket {
        if let Some(ticket) = self.ticket.as_ref() {
            return ticket.clone();
        }

        let generation =
            NEXT_EMERGENCY_PRESENTATION_SHUTDOWN_GENERATION.fetch_add(1, Ordering::Relaxed);
        assert_ne!(
            generation, 0,
            "emergency presentation-shutdown generation space exhausted"
        );
        let ticket = WindowPresentationShutdownTicket::new(self.window_id, generation);
        self.ticket = Some(ticket.clone());
        ticket
    }
}

enum FrameSource {
    AppKit(Rc<AppKitFrames>),
    DisplayLink(Option<WindowFrameSource>),
}

#[derive(Clone, Copy)]
struct TrafficLightFrames {
    titlebar: NSRect,
    close: NSRect,
    minimize: NSRect,
    zoom: NSRect,
}

struct TrafficLightButtons {
    close: Retained<NSButton>,
    minimize: Retained<NSButton>,
    zoom: Retained<NSButton>,
}

struct MacWindowCallbackRetirement {
    request_frame_callback: Option<Rc<dyn Fn(RequestFrameOptions)>>,
    event_callback: PlatformInputCallbackSlot,
    input_handler: PlatformInputHandlerSlot,
    should_close_callback: PlatformShouldCloseCallbackSlot,
    mutation_callback: Option<Rc<dyn Fn(PlatformWindowMutationObservation)>>,
    activate_callback: Option<Rc<dyn Fn(PlatformWindowActiveStatusObservation)>>,
    active_source_callback: Option<Rc<dyn Fn() -> Option<PlatformWindowActiveStatusSource>>>,
    resize_callback: Option<Rc<dyn Fn(Size<Pixels>, f32)>>,
    moved_callback: Option<Rc<dyn Fn()>>,
    display_changed_callback: Option<Box<dyn FnMut()>>,
    window_state_change_callback: Option<Rc<dyn Fn()>>,
    appearance_changed_callback: Option<Rc<dyn Fn()>>,
    visibility_observer: MacWindowVisibilityObserver,
    external_drag: Option<Rc<MacExternalDrag>>,
    simple_fullscreen_state: Option<SimpleFullscreenState>,
    deferred_frame: Option<MacDeferredFrame>,
    accesskit_adapter: Option<accesskit_macos::SubclassingAdapter>,
    blurred_view: Option<Retained<NSView>>,
}

impl MacWindowCallbackRetirement {
    fn retire(self, panic_boundary: &mut MacWindowCallbackPanicBoundary) {
        // Split ownership before entering any catch. One callback's unwinding must never
        // automatically drop the remaining callbacks before their own isolation boundary.
        let Self {
            request_frame_callback,
            event_callback,
            input_handler,
            should_close_callback,
            mutation_callback,
            activate_callback,
            active_source_callback,
            resize_callback,
            moved_callback,
            display_changed_callback,
            window_state_change_callback,
            appearance_changed_callback,
            visibility_observer,
            external_drag,
            simple_fullscreen_state,
            deferred_frame,
            accesskit_adapter,
            blurred_view,
        } = self;
        panic_boundary.deliver(move || {
            deferred_frame::complete(deferred_frame, PlatformWindowPresentOutcome::Rejected)
        });
        panic_boundary.deliver(move || event_callback.terminate());
        panic_boundary.deliver(move || input_handler.terminate());
        panic_boundary.deliver(move || should_close_callback.terminate());
        panic_boundary.deliver(move || drop(request_frame_callback));
        panic_boundary.deliver(move || drop(mutation_callback));
        panic_boundary.deliver(move || drop(activate_callback));
        panic_boundary.deliver(move || drop(active_source_callback));
        panic_boundary.deliver(move || drop(resize_callback));
        panic_boundary.deliver(move || drop(moved_callback));
        panic_boundary.deliver(move || drop(display_changed_callback));
        panic_boundary.deliver(move || drop(window_state_change_callback));
        panic_boundary.deliver(move || drop(appearance_changed_callback));
        panic_boundary.deliver(move || drop(external_drag));
        panic_boundary.deliver(move || drop(visibility_observer));
        panic_boundary.deliver(move || {
            release_simple_fullscreen_presentation_options(simple_fullscreen_state)
        });
        panic_boundary.deliver(move || drop(accesskit_adapter));
        panic_boundary.deliver(move || drop(blurred_view));
    }
}

struct MacWindowState {
    handle: AnyWindowHandle,
    window_registry: MacWindowRegistry,
    foreground_executor: ForegroundExecutor,
    background_executor: BackgroundExecutor,
    native_window: *mut AnyObject,
    native_view: NonNull<AnyObject>,
    blurred_view: Option<Retained<NSView>>,
    background_appearance: WindowBackgroundAppearance,
    cursor_style: CursorStyle,
    cursor_visible: Arc<AtomicBool>,
    frame_source: FrameSource,
    renderer: WgpuRenderer,
    deferred_frame: Option<MacDeferredFrame>,
    presentation_shutdown_authority: Arc<Mutex<MacPresentationShutdownAuthority>>,
    display_transaction_frame_depth: MacDisplayTransactionFrameDepth,
    request_frame_callback: Option<Rc<dyn Fn(RequestFrameOptions)>>,
    event_callback: PlatformInputCallbackSlot,
    native_pointer_frame: Rc<MacNativePointerPhysicalFrameState>,
    activate_callback: Option<Rc<dyn Fn(PlatformWindowActiveStatusObservation)>>,
    active_status: active_status::MacWindowActiveStatus,
    active_source_callback: Option<Rc<dyn Fn() -> Option<PlatformWindowActiveStatusSource>>>,
    visibility_observer: MacWindowVisibilityObserver,
    resize_callback: Option<Rc<dyn Fn(Size<Pixels>, f32)>>,
    moved_callback: Option<Rc<dyn Fn()>>,
    display_changed_callback: Option<Box<dyn FnMut()>>,
    window_state_change_callback: Option<Rc<dyn Fn()>>,
    mutation_callback: Option<Rc<dyn Fn(PlatformWindowMutationObservation)>>,
    mutations: MacWindowMutations,
    supports_live_mutations: bool,
    should_close_callback: PlatformShouldCloseCallbackSlot,
    close_callback: Option<Box<dyn FnOnce()>>,
    appearance_changed_callback: Option<Rc<dyn Fn()>>,
    input_handler: PlatformInputHandlerSlot,
    last_key_equivalent: Option<KeyDownEvent>,
    last_left_mouse_down_event: Option<Retained<AnyObject>>,
    pointer_button: MacPointerButton,
    external_drag: Option<Rc<MacExternalDrag>>,
    synthetic_drag_counter: usize,
    traffic_light_position: Option<Point<Pixels>>,
    native_titlebar_visible: bool,
    traffic_light_frames: Option<TrafficLightFrames>,
    pre_fullscreen_traffic_light_frames: Option<TrafficLightFrames>,
    transparent_titlebar: bool,
    accepts_pointer_input: bool,
    activation_policy: WindowActivationPolicy,
    is_resizable: bool,
    is_minimizable: bool,
    topmost: bool,
    taskbar_visible: bool,
    previous_modifiers_changed_event: Option<PlatformInput>,
    keystroke_for_do_command: Option<Keystroke>,
    do_command_handled: Option<bool>,
    file_drop_sequence: Option<NSInteger>,
    // Whether the next left-mouse click is also the focusing click.
    first_mouse: bool,
    app_owns_titlebar_drag: bool,
    display_topology: MacDisplayTopologyHandle,
    display_topology_subscription: Option<MacDisplayTopologySubscription>,
    observation_commit: MacWindowObservationCommitCoordinator,
    observation_effects: MacWindowSerialEffectDrain<MacWindowObservationEffectBatch>,
    renderer_geometry: MacRendererGeometry,
    renderer_geometry_initialized: bool,
    native_observation: Option<MacWindowNativeObservation>,
    windowed_restore_bounds: Bounds<Pixels>,
    fullscreen_restore_bounds: Bounds<Pixels>,
    pending_fullscreen_restore_bounds: Option<Bounds<Pixels>>,
    fullscreen_transition: Option<MacFullscreenTransition>,
    simple_fullscreen_state: Option<SimpleFullscreenState>,
    move_tab_to_new_window_callback: Option<Rc<dyn Fn()>>,
    merge_all_windows_callback: Option<Rc<dyn Fn()>>,
    select_next_tab_callback: Option<Rc<dyn Fn()>>,
    select_previous_tab_callback: Option<Rc<dyn Fn()>>,
    toggle_tab_bar_callback: Option<Rc<dyn Fn()>>,
    activated_least_once: bool,
    closed: Arc<AtomicBool>,
    accesskit_adapter: Option<accesskit_macos::SubclassingAdapter>,
    creation_facts: WindowCreationFacts,
    initial_presentation: MacInitialPresentation,
    sheet_session: Option<Rc<MacSheetSession>>,
    transient_ordering_in_progress: bool,
    interaction_quiesced: Arc<AtomicBool>,
    _native_resources: Arc<()>,
}

impl MacWindowState {
    fn native_view(&self) -> &NSView {
        unsafe { self.native_view.cast().as_ref() }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn interaction_is_quiesced(&self) -> bool {
        self.interaction_quiesced.load(Ordering::Acquire)
    }

    fn admits_native_tabbing(&self) -> bool {
        !self.is_closed()
            && !self.interaction_is_quiesced()
            && self.creation_facts.transient_for.is_none()
    }

    fn mark_closed(&mut self) -> MacWindowCallbackRetirement {
        self.closed.store(true, Ordering::Release);
        self.interaction_quiesced.store(true, Ordering::Release);
        self.stop_display_link();
        if let FrameSource::DisplayLink(source) = &mut self.frame_source {
            source.take();
        }
        self.synthetic_drag_counter += 1;
        self.last_left_mouse_down_event = None;
        self.pointer_button.cancel();
        self.native_pointer_frame.invalidate();
        self.file_drop_sequence = None;
        self.fullscreen_transition = None;
        self.observation_commit.cancel();
        self.observation_effects.cancel();
        self.mutations.clear();
        self.display_topology_subscription.take();
        MacWindowCallbackRetirement {
            request_frame_callback: self.request_frame_callback.take(),
            event_callback: self.event_callback.clone(),
            input_handler: self.input_handler.clone(),
            should_close_callback: self.should_close_callback.clone(),
            mutation_callback: self.mutation_callback.take(),
            activate_callback: self.activate_callback.take(),
            active_source_callback: self.active_source_callback.take(),
            resize_callback: self.resize_callback.take(),
            moved_callback: self.moved_callback.take(),
            display_changed_callback: self.display_changed_callback.take(),
            window_state_change_callback: self.window_state_change_callback.take(),
            appearance_changed_callback: self.appearance_changed_callback.take(),
            visibility_observer: mem::take(&mut self.visibility_observer),
            external_drag: self.external_drag.take(),
            simple_fullscreen_state: self.simple_fullscreen_state.take(),
            deferred_frame: self.deferred_frame.take(),
            accesskit_adapter: self.accesskit_adapter.take(),
            blurred_view: self.blurred_view.take(),
        }
    }

    fn move_traffic_light(&mut self) {
        if !self.native_titlebar_visible {
            self.update_native_titlebar_visibility();
        }

        if let Some(traffic_light_position) = self.traffic_light_position {
            if self
                .native_window()
                .styleMask()
                .contains(NSWindowStyleMask::FullScreen)
                && self.fullscreen_transition != Some(MacFullscreenTransition::Exiting)
            {
                self.restore_traffic_light();
                return;
            }

            if self.traffic_light_frames.is_none() {
                self.traffic_light_frames = self.capture_traffic_light_frames();
            }

            let window_height = Pixels::from(self.native_window().frame().size.height);
            if self.traffic_light_frames.is_some() {
                let Some(buttons) = self.traffic_light_buttons() else {
                    return;
                };
                let Some(titlebar_container) = Self::titlebar_container(&buttons.close) else {
                    return;
                };

                let close_frame = buttons.close.frame();
                let minimize_frame = buttons.minimize.frame();
                let button_width = Pixels::from(close_frame.size.width);
                let button_height = Pixels::from(close_frame.size.height);
                let button_padding = Pixels::from(
                    minimize_frame.origin.x - close_frame.origin.x - close_frame.size.width,
                );
                let container_height =
                    button_height + traffic_light_position.y + traffic_light_position.y;

                let mut titlebar_frame = titlebar_container.frame();
                titlebar_frame.size.height = container_height.to_f64();
                titlebar_frame.origin.y = (window_height - container_height).to_f64();

                let minimize_x = traffic_light_position.x + button_width + button_padding;
                let zoom_x = minimize_x + button_width + button_padding;

                titlebar_container.setFrame(titlebar_frame);
                buttons.close.setFrameOrigin(NSPoint::new(
                    traffic_light_position.x.to_f64(),
                    traffic_light_position.y.to_f64(),
                ));
                buttons.minimize.setFrameOrigin(NSPoint::new(
                    minimize_x.to_f64(),
                    traffic_light_position.y.to_f64(),
                ));
                buttons.zoom.setFrameOrigin(NSPoint::new(
                    zoom_x.to_f64(),
                    traffic_light_position.y.to_f64(),
                ));

                titlebar_container.updateTrackingAreas();
                buttons.close.updateTrackingAreas();
                buttons.minimize.updateTrackingAreas();
                buttons.zoom.updateTrackingAreas();
            }
        }
    }

    fn update_native_titlebar_visibility(&self) {
        if self.is_closed() {
            return;
        }
        let Some(close_button) = self
            .native_window()
            .standardWindowButton(NSWindowButton::CloseButton)
        else {
            return;
        };
        if let Some(titlebar_container) = Self::titlebar_container(&close_button) {
            titlebar_container.setHidden(!self.native_titlebar_visible);
        }
    }

    fn capture_traffic_light_frames(&self) -> Option<TrafficLightFrames> {
        let buttons = self.traffic_light_buttons()?;
        let titlebar_container = Self::titlebar_container(&buttons.close)?;

        Some(TrafficLightFrames {
            titlebar: titlebar_container.frame(),
            close: buttons.close.frame(),
            minimize: buttons.minimize.frame(),
            zoom: buttons.zoom.frame(),
        })
    }

    fn native_window(&self) -> &NSWindow {
        unsafe { &*self.native_window.cast::<NSWindow>() }
    }

    fn traffic_light_buttons(&self) -> Option<TrafficLightButtons> {
        let window = self.native_window();
        Some(TrafficLightButtons {
            close: window.standardWindowButton(NSWindowButton::CloseButton)?,
            minimize: window.standardWindowButton(NSWindowButton::MiniaturizeButton)?,
            zoom: window.standardWindowButton(NSWindowButton::ZoomButton)?,
        })
    }

    fn titlebar_container(close_button: &NSButton) -> Option<Retained<NSView>> {
        unsafe {
            let button_container = close_button.superview()?;
            button_container.superview()
        }
    }

    fn restore_traffic_light(&mut self) {
        if let Some(frames) = self.traffic_light_frames.take() {
            let Some(buttons) = self.traffic_light_buttons() else {
                return;
            };
            let Some(titlebar_container) = Self::titlebar_container(&buttons.close) else {
                return;
            };

            buttons.close.setFrame(frames.close);
            buttons.minimize.setFrame(frames.minimize);
            buttons.zoom.setFrame(frames.zoom);
            titlebar_container.setFrame(frames.titlebar);

            titlebar_container.updateTrackingAreas();
            buttons.close.updateTrackingAreas();
            buttons.minimize.updateTrackingAreas();
            buttons.zoom.updateTrackingAreas();
        }
    }

    fn start_display_link(&mut self, window_state: &Arc<Mutex<MacWindowState>>) {
        if self.is_closed() || self.presentation_shutdown_authority.lock().ticket.is_some() {
            self.stop_display_link();
            return;
        }

        let (visible, screen) = (
            self.native_window()
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible),
            self.native_window().screen(),
        );
        if !visible {
            self.stop_display_link();
            return;
        }

        self.stop_display_link();

        if let FrameSource::AppKit(frames) = &self.frame_source {
            let main_thread =
                objc2::MainThreadMarker::new().expect("macOS windows require the main thread");
            let window_state = Arc::downgrade(window_state);
            frames.start(self.native_view(), main_thread, move |generation| {
                if let Some(window_state) = window_state.upgrade() {
                    appkit_frame(&window_state, generation);
                }
            });
            return;
        }

        let Some(screen) = screen else {
            log::debug!(
                "skipping display link start for {:?}: window has no screen",
                self.handle.window_id()
            );
            self.request_layer_display();
            return;
        };

        let Some(display_id) = display_id_for_screen(&screen) else {
            log::debug!(
                "skipping display link start for {:?}: screen returned display id 0",
                self.handle.window_id()
            );
            self.request_layer_display();
            return;
        };

        let FrameSource::DisplayLink(source) = &mut self.frame_source else {
            return;
        };
        let source = source.get_or_insert_with(|| {
            let window_state = Arc::downgrade(window_state);
            WindowFrameSource::new(move || {
                if let Some(window_state) = window_state.upgrade() {
                    step(&window_state);
                }
            })
        });
        if let Err(error) = source.start(display_id) {
            self.log_display_link_start_failure(display_id, error);
            self.request_layer_display();
        }
    }

    fn request_layer_display(&self) {
        self.native_view().setNeedsDisplay(true);
    }

    fn log_display_link_start_failure(
        &self,
        display_id: CGDirectDisplayID,
        error: DisplayLinkError,
    ) {
        let message = format!(
            "{error}; window_id={:?}, display_id={display_id}, closed={}, visible={}",
            self.handle.window_id(),
            self.is_closed(),
            self.native_window()
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible)
        );
        if error.is_transient_create_failure() {
            log::debug!("{message}");
        } else {
            log::warn!("{message}");
        }
    }

    fn stop_display_link(&mut self) {
        match &mut self.frame_source {
            FrameSource::AppKit(frames) => frames.stop(),
            FrameSource::DisplayLink(Some(source)) => source.stop(),
            FrameSource::DisplayLink(None) => {}
        }
    }

    fn committed_native_observation(&self) -> MacWindowNativeObservation {
        self.native_observation
            .expect("an open macOS window must have a committed native observation")
    }

    fn observation_target_generation(&self) -> u64 {
        let committed_generation = self
            .native_observation
            .map(|observation| observation.topology_generation)
            .unwrap_or(0);
        self.display_topology
            .retained_snapshot()
            .map(|snapshot| snapshot.generation())
            .unwrap_or(committed_generation)
            .max(committed_generation)
    }

    fn native_state_expectation(&self) -> MacWindowStateExpectation {
        unsafe {
            let style_mask = self.native_window().styleMask();
            let is_fullscreen = style_mask.contains(NSWindowStyleMask::FullScreen);
            let is_minimized: Bool = msg_send![self.native_window, isMiniaturized];
            let is_maximized: Bool = msg_send![self.native_window, isZoomed];
            MacWindowStateExpectation::new(
                is_minimized == Bool::YES,
                !is_fullscreen && is_maximized == Bool::YES,
            )
        }
    }

    fn pending_observation_event(
        &self,
        kind: MacWindowObservationEvent,
    ) -> MacWindowPendingObservationEvent {
        match self.retained_native_observation() {
            Some(observation) => MacWindowPendingObservationEvent::observed(kind, observation),
            None => MacWindowPendingObservationEvent::unobserved(kind),
        }
    }

    fn sample_native_observation(
        &self,
        topology: &MacDisplayTopologySnapshot,
    ) -> Option<MacWindowNativeObservation> {
        unsafe {
            let window = self.native_window();
            let screen_before = window.screen()?;
            let target_before = topology.validate_native_screen(&screen_before).ok()?;
            let display = target_before.display();
            let screen_frame = screen_before.frame();
            let window_frame = window.frame();
            let content_rect: NSRect =
                msg_send![self.native_window, contentRectForFrameRect: window_frame];
            let content_view = window.contentView()?;
            let content_view_bounds = content_view.bounds();
            let content_view_backing_bounds =
                content_view.convertRectToBacking(content_view_bounds);
            let window_scale_factor: f64 = msg_send![self.native_window, backingScaleFactor];
            let style_mask = window.styleMask();
            let titlebar_appears_transparent: Bool =
                msg_send![self.native_window, titlebarAppearsTransparent];
            let is_minimized: Bool = msg_send![self.native_window, isMiniaturized];
            let is_maximized: Bool = msg_send![self.native_window, isZoomed];
            let is_active = window.isKeyWindow();
            let ignores_mouse_events: Bool = msg_send![self.native_window, ignoresMouseEvents];
            let screen_after = window.screen()?;
            let target_after = topology.validate_native_screen(&screen_after).ok()?;

            if Retained::as_ptr(&screen_before) != Retained::as_ptr(&screen_after)
                || target_before.generation() != topology.generation()
                || target_after.generation() != topology.generation()
                || target_before.display() != target_after.display()
                || !native_rect_is_valid(window_frame)
                || !native_rect_is_valid(content_rect)
                || !native_rect_is_valid(content_view_bounds)
                || !native_rect_is_valid(content_view_backing_bounds)
                || content_rect.size.width != content_view_bounds.size.width
                || content_rect.size.height != content_view_bounds.size.height
                || !backing_scale_matches(
                    content_view_bounds,
                    content_view_backing_bounds,
                    display.scale_factor(),
                )
                || !native_scale_matches(window_scale_factor, display.scale_factor())
            {
                return None;
            }

            let is_fullscreen = style_mask.contains(NSWindowStyleMask::FullScreen);
            let bounds = appkit_content_rect_to_global_client_bounds(
                content_rect,
                screen_frame,
                display.bounds(),
            );
            if !client_bounds_are_valid(bounds) {
                return None;
            }

            Some(MacWindowNativeObservation {
                topology_generation: topology.generation(),
                bounds,
                native_outer_rect: window_frame,
                native_client_rect: content_rect,
                physical_geometry: physical_placement::observe_geometry(
                    topology,
                    display,
                    screen_frame,
                    window_frame,
                    content_rect,
                ),
                display,
                accepts_pointer_input: ignores_mouse_events == Bool::NO,
                is_minimized: is_minimized == Bool::YES,
                is_maximized: !is_fullscreen && is_maximized == Bool::YES,
                is_fullscreen,
                simple_fullscreen_restore_bounds: self
                    .simple_fullscreen_state
                    .map(|saved| saved.bounds),
                is_active,
                style_mask: style_mask.bits(),
                titlebar_appears_transparent: titlebar_appears_transparent == Bool::YES,
            })
        }
    }

    fn stable_native_observation(
        &self,
        topology: &MacDisplayTopologySnapshot,
    ) -> Option<MacWindowNativeObservation> {
        let first = self.sample_native_observation(topology);
        let second = self.sample_native_observation(topology);
        let mut observation = None;
        commit_stable_native_observation(&mut observation, first, second).then_some(())?;
        observation
    }

    fn retained_native_observation(&self) -> Option<MacWindowNativeObservation> {
        let topology = self.display_topology.retained_snapshot()?;
        // Event-bound facts cannot be reconstructed after a later native edge. Retry only within
        // this delegate turn and keep the attempt count bounded.
        (0..3).find_map(|_| self.stable_native_observation(&topology))
    }

    fn native_observation_for_generation(
        &self,
        target_generation: u64,
    ) -> Result<MacWindowNativeObservation, MacWindowNativeObservationRefreshFailure> {
        if self.fullscreen_transition.is_some() {
            return Err(MacWindowNativeObservationRefreshFailure::AwaitFullscreenTerminal);
        }
        let Ok(topology) = self.display_topology.exact_snapshot() else {
            return Err(MacWindowNativeObservationRefreshFailure::AwaitTopologyPublication);
        };
        if topology.generation() < target_generation {
            return Err(MacWindowNativeObservationRefreshFailure::AwaitTopologyPublication);
        }
        self.stable_native_observation(&topology)
            .ok_or(MacWindowNativeObservationRefreshFailure::UnstableNativeSample)
    }

    fn refresh_native_observation(&mut self) -> bool {
        let Ok(observation) = self.native_observation_for_generation(0) else {
            return false;
        };
        self.store_native_observation(observation);
        true
    }

    fn store_native_observation(&mut self, observation: MacWindowNativeObservation) {
        self.native_observation = Some(observation);
        self.accepts_pointer_input = observation.accepts_pointer_input;
        if self.simple_fullscreen_state.is_none()
            && observation.simple_fullscreen_restore_bounds.is_none()
            && !observation.is_fullscreen
            && !observation.is_maximized
            && !observation.is_minimized
        {
            self.windowed_restore_bounds = observation.bounds;
        }
    }

    fn apply_native_observation(
        &mut self,
        observation: MacWindowNativeObservation,
    ) -> MacWindowNativeObservationChanges {
        let changes =
            MacWindowNativeObservationChanges::between(self.native_observation, observation);
        self.store_native_observation(observation);
        self.update_renderer_geometry(observation.renderer_geometry());
        changes
    }

    fn update_renderer_geometry(&mut self, geometry: MacRendererGeometry) -> bool {
        if self.renderer_geometry_initialized && self.renderer_geometry == geometry {
            return false;
        }

        if let Some(layer) = wgpu_surface::layer(self.native_view()) {
            layer.setContentsScale(geometry.scale_factor as f64);
        }
        self.renderer.update_drawable_size(
            geometry
                .content_size
                .to_device_pixels(geometry.scale_factor),
        );
        self.renderer_geometry = geometry;
        self.renderer_geometry_initialized = true;
        true
    }

    fn is_maximized(&self) -> bool {
        self.committed_native_observation().is_maximized
    }

    fn is_fullscreen(&self) -> bool {
        self.committed_native_observation().is_fullscreen
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.committed_native_observation().bounds
    }

    fn content_size(&self) -> Size<Pixels> {
        self.committed_native_observation().bounds.size
    }

    fn scale_factor(&self) -> f32 {
        self.committed_native_observation().display.scale_factor()
    }

    fn window_bounds(&self) -> WindowBounds {
        let observation = self.committed_native_observation();
        self.window_bounds_from_client_bounds(
            observation.bounds,
            observation.is_fullscreen,
            observation.is_maximized,
            observation.simple_fullscreen_restore_bounds,
        )
    }

    fn window_bounds_from_client_bounds(
        &self,
        bounds: Bounds<Pixels>,
        is_fullscreen: bool,
        is_maximized: bool,
        observed_simple_fullscreen_restore_bounds: Option<Bounds<Pixels>>,
    ) -> WindowBounds {
        simple_fullscreen::window_bounds_from_client_bounds(
            bounds,
            is_fullscreen,
            is_maximized,
            self.fullscreen_restore_bounds,
            self.windowed_restore_bounds,
            self.simple_fullscreen_state
                .map(|saved| saved.bounds)
                .or(observed_simple_fullscreen_restore_bounds),
        )
    }
}

unsafe impl Send for MacWindowState {}

pub(crate) struct MacWindow(
    Arc<Mutex<MacWindowState>>,
    Arc<Mutex<MacPresentationShutdownAuthority>>,
    // Native disposal has either completed synchronously or been queued on the main executor.
    bool,
    Option<MacWindowRegistration>,
    Option<Rc<AppKitFrames>>,
);

struct MacNativeObjectConstructionGuard {
    object: *mut AnyObject,
}

impl MacNativeObjectConstructionGuard {
    unsafe fn new(object: *mut AnyObject) -> Self {
        debug_assert!(!object.is_null());
        Self { object }
    }

    fn disarm(&mut self) {
        self.object = ptr::null_mut::<AnyObject>();
    }

    unsafe fn into_autoreleased(mut self) -> *mut AnyObject {
        let object = self.object;
        self.disarm();
        unsafe { msg_send![object, autorelease] }
    }
}

impl Drop for MacNativeObjectConstructionGuard {
    fn drop(&mut self) {
        if !self.object.is_null() {
            unsafe {
                let _: () = msg_send![self.object, release];
            }
        }
    }
}

struct MacWindowConstructionGuard<'a> {
    window: &'a mut MacWindow,
    armed: bool,
}

impl<'a> MacWindowConstructionGuard<'a> {
    fn new(window: &'a mut MacWindow) -> Self {
        Self {
            window,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for MacWindowConstructionGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.window.dispose_native_window(true);
        }
    }
}

struct MacTransientAttachmentGuard {
    owner: MacTransientOwnerLease,
    child_window: Retained<AnyObject>,
    expected_child: AnyWindowHandle,
    expected_level: NSInteger,
    prior_parent: Option<Retained<AnyObject>>,
    prior_visible: bool,
    armed: bool,
}

struct MacTransientOrderingScope {
    window_state: Weak<Mutex<MacWindowState>>,
    native_window: *mut AnyObject,
}

impl MacTransientOrderingScope {
    fn begin(window_state: &Arc<Mutex<MacWindowState>>) -> Option<Self> {
        let native_window = {
            let mut state = window_state.lock();
            if state.is_closed()
                || state.interaction_is_quiesced()
                || state.transient_ordering_in_progress
            {
                return None;
            }
            state.transient_ordering_in_progress = true;
            state.native_window
        };
        Some(Self {
            window_state: Arc::downgrade(window_state),
            native_window,
        })
    }
}

impl Drop for MacTransientOrderingScope {
    fn drop(&mut self) {
        let Some(window_state) = self.window_state.upgrade() else {
            return;
        };
        let mut state = window_state.lock();
        if state.native_window == self.native_window {
            state.transient_ordering_in_progress = false;
        }
    }
}

impl MacTransientAttachmentGuard {
    fn prepare(
        owner: MacTransientOwnerLease,
        child_window: *mut AnyObject,
        expected_child: AnyWindowHandle,
    ) -> Result<Self> {
        anyhow::ensure!(
            owner.is_current(),
            "transient owner is no longer current before AppKit attachment"
        );
        anyhow::ensure!(
            unsafe { native_window_matches_handle(child_window, expected_child) },
            "macOS transient child changed before AppKit attachment"
        );
        anyhow::ensure!(
            owner.native_window() != child_window,
            "a macOS transient window cannot own itself"
        );
        let parent_before: *mut AnyObject = unsafe { msg_send![child_window, parentWindow] };
        anyhow::ensure!(
            parent_before.is_null() || parent_before == owner.native_window(),
            "macOS transient window already has an unexpected native parent"
        );
        let child_level: NSInteger = unsafe { msg_send![child_window, level] };
        let child_visible: Bool = unsafe { msg_send![child_window, isVisible] };
        let guard = Self {
            owner,
            child_window: unsafe { Retained::retain(child_window) }
                .ok_or_else(|| anyhow!("macOS transient child has no native object"))?,
            expected_child,
            expected_level: child_level,
            prior_parent: unsafe { Retained::retain(parent_before) },
            prior_visible: child_visible == Bool::YES,
            armed: true,
        };

        unsafe {
            if !parent_before.is_null() {
                let _: () = msg_send![parent_before, removeChildWindow: child_window];
            }
            let parent_after_detach: *mut AnyObject = msg_send![child_window, parentWindow];
            anyhow::ensure!(
                parent_after_detach.is_null(),
                "macOS transient child could not leave its previous sibling order"
            );
            anyhow::ensure!(
                guard.owner.is_current(),
                "transient owner retired while preparing AppKit attachment"
            );
            let _: () = msg_send![
                guard.owner.native_window(),
                addChildWindow: child_window,
                ordered: NSWindowOrderingMode::Above
            ];
            let _: () = msg_send![child_window, setLevel: child_level];
        }
        let parent_after: *mut AnyObject = unsafe { msg_send![child_window, parentWindow] };
        let level_after: NSInteger = unsafe { msg_send![child_window, level] };
        anyhow::ensure!(
            guard.owner.is_current()
                && parent_after == guard.owner.native_window()
                && level_after == child_level,
            "macOS transient owner or window level changed while the native relationship was installed"
        );
        Ok(guard)
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn is_committed(&self, expected_child: AnyWindowHandle) -> bool {
        let child_window = Retained::as_ptr(&self.child_window).cast_mut();
        let parent_window: *mut AnyObject = unsafe { msg_send![child_window, parentWindow] };
        let child_level: NSInteger = unsafe { msg_send![child_window, level] };
        self.owner.is_presentable()
            && parent_window == self.owner.native_window()
            && child_level == self.expected_level
            && unsafe { native_window_matches_handle(child_window, expected_child) }
    }

    fn commit_after_owner_retirement(&self) -> bool {
        if self.owner.state() != MacTransientOwnerLeaseState::Retired {
            return false;
        }
        let child_window = Retained::as_ptr(&self.child_window).cast_mut();
        if !unsafe { native_window_matches_handle(child_window, self.expected_child) } {
            return false;
        }
        if detach_retired_mac_transient_owner(
            child_window,
            self.owner.handle(),
            Some(self.owner.native_window()),
        )
        .is_err()
        {
            return false;
        }
        unsafe {
            let _: () = msg_send![child_window, setLevel: self.expected_level];
        }
        let parent_after: *mut AnyObject = unsafe { msg_send![child_window, parentWindow] };
        let level_after: NSInteger = unsafe { msg_send![child_window, level] };
        let visible_after: Bool = unsafe { msg_send![child_window, isVisible] };
        let committed = parent_after.is_null()
            && level_after == self.expected_level
            && visible_after == Bool::YES
            && unsafe { native_window_matches_handle(child_window, self.expected_child) };
        committed
    }

    fn rollback(&self) {
        let child_window = Retained::as_ptr(&self.child_window).cast_mut();
        for _ in 0..2 {
            // Quiescence revokes forward interaction authority, but an exact live child must
            // still receive the native compensation for side effects already performed.
            if !unsafe { native_window_is_exact_live_handle(child_window, self.expected_child) } {
                return;
            }
            let expected_parent = self
                .owner
                .is_current()
                .then(|| {
                    self.prior_parent
                        .as_ref()
                        .map(|parent| Retained::as_ptr(parent).cast_mut())
                })
                .flatten();
            let current_parent: *mut AnyObject = unsafe { msg_send![child_window, parentWindow] };
            if !current_parent.is_null() && Some(current_parent) != expected_parent {
                unsafe {
                    let _: () = msg_send![current_parent, removeChildWindow: child_window];
                }
            }
            let parent_after_remove: *mut AnyObject =
                unsafe { msg_send![child_window, parentWindow] };
            if let Some(expected_parent) = expected_parent {
                if parent_after_remove != expected_parent {
                    if !parent_after_remove.is_null() {
                        continue;
                    }
                    unsafe {
                        let _: () = msg_send![
                            expected_parent,
                            addChildWindow: child_window,
                            ordered: NSWindowOrderingMode::Above
                        ];
                    }
                }
            } else if !parent_after_remove.is_null() {
                continue;
            }

            unsafe {
                let _: () = msg_send![child_window, setLevel: self.expected_level];
                if self.prior_visible {
                    let _: () = msg_send![child_window, orderFront: ptr::null_mut::<AnyObject>()];
                } else {
                    let _: () = msg_send![child_window, orderOut: ptr::null_mut::<AnyObject>()];
                }
            }
            let committed_parent: *mut AnyObject = unsafe { msg_send![child_window, parentWindow] };
            let committed_level: NSInteger = unsafe { msg_send![child_window, level] };
            let committed_visible: Bool = unsafe { msg_send![child_window, isVisible] };
            let parent_restored = expected_parent.map_or_else(
                || committed_parent.is_null(),
                |expected_parent| committed_parent == expected_parent,
            );
            if parent_restored
                && committed_level == self.expected_level
                && (committed_visible == Bool::YES) == self.prior_visible
            {
                return;
            }
        }
        log::error!(
            "failed to restore a macOS transient window's parent, visibility, and level after a rejected presentation transaction"
        );
    }
}

impl Drop for MacTransientAttachmentGuard {
    fn drop(&mut self) {
        if self.armed {
            self.rollback();
        }
    }
}

unsafe fn detach_native_transient_relationships(native_window: *mut AnyObject) {
    let Some(native_window) = (unsafe { native_window.cast::<NSWindow>().as_ref() }) else {
        return;
    };
    if let Some(parent_window) = native_window.parentWindow() {
        parent_window.removeChildWindow(native_window);
    }

    let Some(child_windows) = native_window.childWindows() else {
        return;
    };
    let retained_children = child_windows
        .iter()
        .filter(|child| unsafe { is_gpui_window(Retained::as_ptr(child).cast_mut().cast()) })
        .collect::<Vec<_>>();
    for child_window in retained_children {
        if child_window
            .parentWindow()
            .is_some_and(|parent| std::ptr::eq(&*parent, native_window))
        {
            native_window.removeChildWindow(&child_window);
        }
    }
}

unsafe fn native_window_matches_handle(
    native_window: *mut AnyObject,
    expected_handle: AnyWindowHandle,
) -> bool {
    unsafe {
        native_window_satisfies_handle(
            native_window,
            expected_handle,
            MacNativeWindowHandleRequirement::InteractionAdmitted,
        )
    }
}

unsafe fn native_window_is_exact_live_handle(
    native_window: *mut AnyObject,
    expected_handle: AnyWindowHandle,
) -> bool {
    unsafe {
        native_window_satisfies_handle(
            native_window,
            expected_handle,
            MacNativeWindowHandleRequirement::ExactLive,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MacNativeWindowHandleRequirement {
    ExactLive,
    InteractionAdmitted,
}

impl MacNativeWindowHandleRequirement {
    fn accepts_lifecycle(self, is_closed: bool, interaction_is_quiesced: bool) -> bool {
        !is_closed && (self == Self::ExactLive || !interaction_is_quiesced)
    }
}

unsafe fn native_window_satisfies_handle(
    native_window: *mut AnyObject,
    expected_handle: AnyWindowHandle,
    requirement: MacNativeWindowHandleRequirement,
) -> bool {
    unsafe {
        if native_window.is_null() || !is_gpui_window(native_window) {
            return false;
        }
        let state = get_window_state(&*native_window);
        let Some(state) = state.try_lock() else {
            return false;
        };
        state.native_window == native_window
            && state.handle == expected_handle
            && requirement.accepts_lifecycle(state.is_closed(), state.interaction_is_quiesced())
    }
}

unsafe fn native_window_has_handle(
    native_window: *mut AnyObject,
    expected_handle: AnyWindowHandle,
) -> bool {
    unsafe {
        if native_window.is_null() || !is_gpui_window(native_window) {
            return false;
        }
        let state = get_window_state(&*native_window);
        let Some(state) = state.try_lock() else {
            return false;
        };
        state.native_window == native_window && state.handle == expected_handle
    }
}

fn detach_retired_mac_transient_owner(
    native_window: *mut AnyObject,
    expected_owner: AnyWindowHandle,
    expected_parent: Option<*mut AnyObject>,
) -> Result<()> {
    let current_parent: *mut AnyObject = unsafe { msg_send![native_window, parentWindow] };
    let was_visible: Bool = unsafe { msg_send![native_window, isVisible] };
    if !current_parent.is_null() {
        let parent_matches = expected_parent
            .is_some_and(|expected_parent| current_parent == expected_parent)
            || expected_parent.is_none()
                && unsafe { native_window_has_handle(current_parent, expected_owner) };
        anyhow::ensure!(
            parent_matches,
            "macOS transient child has an unexpected native parent after owner retirement"
        );
        unsafe {
            let _: () = msg_send![current_parent, removeChildWindow: native_window];
        }
    }
    let parent_after: *mut AnyObject = unsafe { msg_send![native_window, parentWindow] };
    anyhow::ensure!(
        parent_after.is_null(),
        "macOS transient child remained attached after owner retirement"
    );
    unsafe {
        if was_visible == Bool::YES {
            let _: () = msg_send![native_window, orderFront: ptr::null_mut::<AnyObject>()];
        } else {
            let _: () = msg_send![native_window, orderOut: ptr::null_mut::<AnyObject>()];
        }
    }
    let visible_after: Bool = unsafe { msg_send![native_window, isVisible] };
    anyhow::ensure!(
        visible_after == was_visible,
        "macOS transient child visibility changed while retiring its owner"
    );
    Ok(())
}

fn prepare_mac_transient_attachment(
    native_window: *mut AnyObject,
    expected_window: AnyWindowHandle,
    transient_for: Option<AnyWindowHandle>,
    registry: &MacWindowRegistry,
) -> Result<Option<MacTransientAttachmentGuard>> {
    let Some(expected_owner) = transient_for else {
        return Ok(None);
    };
    anyhow::ensure!(
        unsafe { native_window_matches_handle(native_window, expected_window) },
        "macOS transient child changed before native presentation"
    );

    let owner = match registry.observe_transient_owner(expected_owner) {
        MacTransientOwnerResolution::Current(owner) => owner,
        MacTransientOwnerResolution::Retired(owner) => {
            detach_retired_mac_transient_owner(
                native_window,
                expected_owner,
                Some(owner.native_window()),
            )?;
            return Ok(None);
        }
        MacTransientOwnerResolution::Gone => {
            detach_retired_mac_transient_owner(native_window, expected_owner, None)?;
            return Ok(None);
        }
        MacTransientOwnerResolution::Busy => {
            return Err(anyhow!(
                "macOS transient owner authority is busy during native presentation"
            ));
        }
    };
    if !owner.is_presentable() {
        if detach_mac_transient_after_concurrent_owner_retirement(
            native_window,
            expected_window,
            expected_owner,
            registry,
        )? {
            return Ok(None);
        }
        return Err(anyhow!(
            "macOS transient owner is not visible on the active Space"
        ));
    }

    match MacTransientAttachmentGuard::prepare(owner, native_window, expected_window) {
        Ok(attachment) => Ok(Some(attachment)),
        Err(error) => {
            if detach_mac_transient_after_concurrent_owner_retirement(
                native_window,
                expected_window,
                expected_owner,
                registry,
            )? {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

fn detach_mac_transient_after_concurrent_owner_retirement(
    native_window: *mut AnyObject,
    expected_window: AnyWindowHandle,
    expected_owner: AnyWindowHandle,
    registry: &MacWindowRegistry,
) -> Result<bool> {
    if !unsafe { native_window_matches_handle(native_window, expected_window) } {
        return Ok(false);
    }
    match registry.observe_transient_owner(expected_owner) {
        MacTransientOwnerResolution::Retired(owner) => {
            detach_retired_mac_transient_owner(
                native_window,
                expected_owner,
                Some(owner.native_window()),
            )?;
            Ok(true)
        }
        MacTransientOwnerResolution::Gone => {
            detach_retired_mac_transient_owner(native_window, expected_owner, None)?;
            Ok(true)
        }
        MacTransientOwnerResolution::Current(_) | MacTransientOwnerResolution::Busy => Ok(false),
    }
}

struct MacTransientPresentationTransaction {
    attachment: Option<MacTransientAttachmentGuard>,
    _ordering_scope: Option<MacTransientOrderingScope>,
    expected_child: AnyWindowHandle,
    native_window: *mut AnyObject,
    proof: MacTransientPresentationProof,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MacTransientPresentationProof {
    Visible,
    VisibleAndKey,
}

impl MacTransientPresentationProof {
    fn is_satisfied(self, native_window: *mut AnyObject, expected_child: AnyWindowHandle) -> bool {
        let visible: Bool = unsafe { msg_send![native_window, isVisible] };
        if visible != Bool::YES
            || !unsafe { native_window_matches_handle(native_window, expected_child) }
        {
            return false;
        }
        if self == Self::VisibleAndKey {
            let Some(marker) = crate::macos::main_thread_marker() else {
                return false;
            };
            unsafe {
                let app = NSApplication::sharedApplication(marker);
                let key_window: *mut AnyObject = msg_send![&*app, keyWindow];
                if key_window != native_window {
                    return false;
                }
            }
        }
        true
    }
}

impl MacTransientPresentationTransaction {
    fn begin(
        window_state: &Arc<Mutex<MacWindowState>>,
        native_window: *mut AnyObject,
        expected_child: AnyWindowHandle,
        transient_for: Option<AnyWindowHandle>,
        registry: &MacWindowRegistry,
        proof: MacTransientPresentationProof,
    ) -> Result<Self> {
        if proof == MacTransientPresentationProof::VisibleAndKey {
            anyhow::ensure!(
                proof.is_satisfied(native_window, expected_child),
                "macOS transient child lost exact key-window authority before sibling ordering"
            );
        }
        let ordering_scope = if transient_for.is_some() {
            Some(
                MacTransientOrderingScope::begin(window_state).ok_or_else(|| {
                    anyhow!("macOS transient sibling ordering is already in progress")
                })?,
            )
        } else {
            None
        };
        let attachment = prepare_mac_transient_attachment(
            native_window,
            expected_child,
            transient_for,
            registry,
        )?;
        Ok(Self {
            attachment,
            _ordering_scope: ordering_scope,
            expected_child,
            native_window,
            proof,
        })
    }

    fn commit(mut self) -> bool {
        if !self
            .proof
            .is_satisfied(self.native_window, self.expected_child)
        {
            return false;
        }
        if let Some(attachment) = self.attachment.as_ref() {
            if !attachment.is_committed(self.expected_child)
                && !attachment.commit_after_owner_retirement()
            {
                return false;
            }
        }
        if !self
            .proof
            .is_satisfied(self.native_window, self.expected_child)
        {
            return false;
        }
        if let Some(attachment) = self.attachment.as_mut() {
            attachment.disarm();
        }
        true
    }
}

struct MacWindowInteractionQuiescenceTarget {
    native_window: Retained<AnyObject>,
    window_state: Weak<Mutex<MacWindowState>>,
    quiesced: Arc<AtomicBool>,
}

impl MacWindowInteractionQuiescenceTarget {
    unsafe fn new(
        native_window: *mut AnyObject,
        window_state: Weak<Mutex<MacWindowState>>,
        quiesced: Arc<AtomicBool>,
    ) -> Self {
        Self {
            native_window: unsafe { Retained::retain(native_window) }
                .expect("a quiescence target has a native window"),
            window_state,
            quiesced,
        }
    }

    fn revoke(&self) {
        // Closing the logical gate and completing AppKit cleanup are separate
        // authorities. Retry every idempotent native effect until this call
        // returns; the platform quiescence receipt is the completion proof.
        self.quiesced.store(true, Ordering::Release);

        let external_drag = self.window_state.upgrade().and_then(|window_state| {
            let mut state = window_state.lock();
            state.synthetic_drag_counter += 1;
            state.last_left_mouse_down_event = None;
            state.pointer_button.cancel();
            state.file_drop_sequence = None;
            state.external_drag.take()
        });
        drop(external_drag);

        unsafe {
            let native_window = Retained::as_ptr(&self.native_window).cast_mut();
            let _: () = msg_send![native_window, setIgnoresMouseEvents: Bool::YES];
            let _: () = msg_send![native_window, setMovable: Bool::NO];
            let _: () = msg_send![native_window, resignKeyWindow];
        }

        let a11y_events = self.window_state.upgrade().and_then(|window_state| {
            let mut state = window_state.lock();
            if state.is_closed() {
                None
            } else {
                state
                    .accesskit_adapter
                    .as_mut()
                    .and_then(|adapter| adapter.update_view_focus_state(false))
            }
        });
        if let Some(events) = a11y_events {
            events.raise();
        }
    }
}

impl MacWindow {
    fn borrowed_command_target(window_state: Arc<Mutex<MacWindowState>>) -> Self {
        let shutdown_authority = window_state.lock().presentation_shutdown_authority.clone();
        Self(window_state, shutdown_authority, true, None, None)
    }

    fn dispose_native_window(&mut self, synchronously: bool) {
        if self.2 {
            return;
        }
        self.2 = true;
        self.3.take();

        let shutdown = self.1.lock().ticket();
        if quiesce_presentation_surface(&self.0, &shutdown)
            == PlatformPresentationShutdownOutcome::Quiesced
        {
            Self::dispose_quiesced_window(&self.0, synchronously);
            return;
        }

        let window_state = self.0.clone();
        let (foreground, background, view) = {
            let state = window_state.lock();
            (
                state.foreground_executor.clone(),
                state.background_executor.clone(),
                unsafe { Retained::retain(state.native_view.as_ptr()) }
                    .expect("native disposal retains its view"),
            )
        };
        foreground
            .spawn(async move {
                let _view = view;
                while quiesce_presentation_surface(&window_state, &shutdown)
                    != PlatformPresentationShutdownOutcome::Quiesced
                {
                    background.timer(native_close::RETRY_DELAY).await;
                }
                Self::dispose_quiesced_window(&window_state, synchronously);
            })
            .detach();
    }

    fn dispose_quiesced_window(window_state: &Arc<Mutex<MacWindowState>>, synchronously: bool) {
        let (retirement, window, foreground_executor) = {
            let mut state = window_state.lock();
            let retirement = state.mark_closed();
            let window = state.native_window;
            unsafe {
                let _: () =
                    msg_send![state.native_window, setDelegate: ptr::null_mut::<AnyObject>()];
            }
            (retirement, window, state.foreground_executor.clone())
        };
        let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
        retirement.retire(&mut panic_boundary);
        let sheets = sheet::detach_related(window_state);
        unsafe {
            detach_native_transient_relationships(window);
        }

        if synchronously {
            let _sheets = sheets;
            unsafe {
                let window = &*window;
                let superclass = window_callback_superclass(window);
                let _: () = msg_send![super(window, superclass), close];
                let _: () = msg_send![window, release];
            }
        } else {
            foreground_executor
                .spawn(async move {
                    let _sheets = sheets;
                    unsafe {
                        let _: () = msg_send![window, close];
                        let _: *mut AnyObject = msg_send![window, autorelease];
                    }
                })
                .detach();
        }
        panic_boundary.isolate_at_native_boundary("a macOS native window disposal");
    }

    pub fn open(
        handle: AnyWindowHandle,
        WindowParams {
            window_bounds,
            titlebar,
            kind,
            is_movable,
            app_owns_titlebar_drag,
            is_resizable,
            is_minimizable,
            accepts_pointer_input,
            focus_on_appearing,
            activation_policy,
            transient_for,
            show,
            display_id: _,
            window_min_size,
            tabbing_identifier,
            use_display_p3,
            ..
        }: WindowParams,
        transient_owner: Option<MacTransientOwnerLease>,
        window_registry: MacWindowRegistry,
        display_topology: MacDisplayTopologyHandle,
        display_snapshot: MacDisplayTopologySnapshot,
        target_display: ValidatedMacDisplayTarget,
        cursor_visible: Arc<AtomicBool>,
        foreground_executor: ForegroundExecutor,
        background_executor: BackgroundExecutor,
        renderer_context: GpuContext,
        main_thread: MainThreadMarker,
    ) -> Result<Self> {
        validate_macos_window_kind(&kind)?;
        match (transient_for, transient_owner.as_ref()) {
            (Some(requested), Some(owner)) if requested == owner.handle() => {}
            (None, None) => {}
            _ => {
                return Err(anyhow!(
                    "macOS transient owner resolution did not match the requested owner"
                ));
            }
        }
        anyhow::ensure!(
            transient_for.is_none() || !matches!(kind, WindowKind::PopUp),
            "macOS popup windows do not support a transient owner relationship"
        );
        anyhow::ensure!(
            transient_for.is_none() || tabbing_identifier.is_none(),
            "macOS transient windows cannot also join a native tab group"
        );
        let display = target_display.display();
        if target_display.generation() != display_snapshot.generation()
            || display_snapshot.display(display.id()) != Some(display)
        {
            return Err(anyhow!(
                "the resolved macOS display target does not belong to the creation snapshot"
            ));
        }

        let native_resources = window_registry.retain_native_resources();
        autoreleasepool(|_| unsafe {
            let creation = MacWindowCreationProjection::new(
                window_bounds,
                &kind,
                accepts_pointer_input,
                focus_on_appearing,
                activation_policy,
            );
            let bounds = creation.bounds;

            let allows_automatic_window_tabbing = tabbing_identifier.is_some();
            let initial_presentation = MacInitialPresentation {
                show,
                dialog: kind == WindowKind::Dialog,
                allows_automatic_window_tabbing,
                state: creation.state,
                mapped: false,
                completed: false,
            };
            let creation_facts = WindowCreationFacts {
                show,
                focus_on_appearing: creation.focus_on_appearing,
                transient_for,
            };
            if transient_for.is_none() {
                NSWindow::setAllowsAutomaticWindowTabbing(
                    allows_automatic_window_tabbing,
                    main_thread,
                );
            }

            let mut style_mask;
            if let Some(titlebar) = titlebar.as_ref() {
                style_mask = NSWindowStyleMask::Closable | NSWindowStyleMask::Titled;

                if is_resizable {
                    style_mask |= NSWindowStyleMask::Resizable;
                }

                if is_minimizable {
                    style_mask |= NSWindowStyleMask::Miniaturizable;
                }

                if titlebar.appears_transparent {
                    style_mask |= NSWindowStyleMask::FullSizeContentView;
                }
            } else {
                style_mask = NSWindowStyleMask::Titled | NSWindowStyleMask::FullSizeContentView;
            }

            let native_window: *mut AnyObject = match kind {
                _ if creation.requires_nonactivating_panel() => {
                    style_mask |= NSWindowStyleMask::NonactivatingPanel;
                    msg_send![PANEL_CLASS, alloc]
                }
                WindowKind::Normal => {
                    msg_send![WINDOW_CLASS, alloc]
                }
                WindowKind::PopUp => {
                    style_mask |= NSWindowStyleMask::NonactivatingPanel;
                    msg_send![PANEL_CLASS, alloc]
                }
                WindowKind::Floating | WindowKind::Dialog => {
                    msg_send![PANEL_CLASS, alloc]
                }
                WindowKind::AnchoredPopup(_) => return Err(PopupNotSupportedError.into()),
            };

            let target_screen = target_display.screen();
            let screen_frame = target_screen.frame();
            let display_bounds = display.bounds();
            let content_rect =
                global_client_bounds_to_appkit_content_rect(bounds, screen_frame, display_bounds);

            let native_window: *mut AnyObject = msg_send![
                native_window,
                initWithContentRect: content_rect,
                styleMask: style_mask,
                backing: NSBackingStoreType::Buffered,
                defer: Bool::NO,
                screen: target_screen
            ];
            assert!(!native_window.is_null());
            let mut native_window_ownership = MacNativeObjectConstructionGuard::new(native_window);
            if creation.requires_nonactivating_panel() {
                let hides_on_deactivate = creation.panel_hides_on_deactivate().to_objc();
                let _: () = msg_send![native_window, setHidesOnDeactivate: hides_on_deactivate];
                let becomes_key_only_if_needed = creation.becomes_key_only_if_needed().to_objc();
                let _: () = msg_send![
                    native_window,
                    setBecomesKeyOnlyIfNeeded: becomes_key_only_if_needed
                ];
            }
            #[expect(
                deprecated,
                reason = "Registration matches property-list file-drop decoding"
            )]
            let () = msg_send![
                native_window,
                registerForDraggedTypes:
                    &*NSArray::from_slice(&[NSFilenamesPboardType])
            ];
            let () = msg_send![
                native_window,
                setReleasedWhenClosed: Bool::NO
            ];
            if transient_for.is_some() {
                let _: () =
                    msg_send![native_window, setTabbingMode: NSWindowTabbingMode::Disallowed];
                let _: () =
                    msg_send![native_window, setTabbingIdentifier:ptr::null_mut::<AnyObject>()];
            }

            let content_view = (&*native_window.cast::<NSWindow>())
                .contentView()
                .ok_or_else(|| anyhow!("AppKit created a window without a content view"))?;
            let native_view: *mut AnyObject = msg_send![VIEW_CLASS, alloc];
            let content_bounds = content_view.bounds();
            let native_view: *mut AnyObject = msg_send![native_view, initWithFrame: content_bounds];
            assert!(!native_view.is_null());
            let native_view_ownership = MacNativeObjectConstructionGuard::new(native_view);
            let view = &*native_view.cast::<NSView>();
            wgpu_surface::install_layer(view, display.scale_factor());
            let renderer = WgpuRenderer::new(
                renderer_context,
                &AppKitSurfaceHandle::new(view),
                WgpuSurfaceConfig {
                    size: size(
                        px(content_bounds.size.width as f32),
                        px(content_bounds.size.height as f32),
                    )
                    .to_device_pixels(display.scale_factor()),
                    transparent: false,
                    preferred_present_mode: None,
                },
                None,
            )
            .context("creating the WGPU AppKit surface")?;
            if use_display_p3 {
                log::warn!("macOS GPUI chrome uses sRGB presentation");
            }

            let presentation_shutdown_authority = Arc::new(Mutex::new(
                MacPresentationShutdownAuthority::new(handle.window_id()),
            ));
            let appkit_frames = AppKitFrames::is_available().then(Rc::<AppKitFrames>::default);
            let mut window = Self(
                Arc::new(Mutex::new(MacWindowState {
                    handle,
                    window_registry: window_registry.clone(),
                    foreground_executor,
                    background_executor,
                    native_window,
                    native_view: NonNull::new_unchecked(native_view),
                    blurred_view: None,
                    background_appearance: WindowBackgroundAppearance::Opaque,
                    cursor_style: CursorStyle::Arrow,
                    cursor_visible,
                    frame_source: match &appkit_frames {
                        Some(frames) => FrameSource::AppKit(frames.clone()),
                        None => FrameSource::DisplayLink(None),
                    },
                    renderer,
                    deferred_frame: None,
                    presentation_shutdown_authority: presentation_shutdown_authority.clone(),
                    display_transaction_frame_depth: MacDisplayTransactionFrameDepth::default(),
                    request_frame_callback: None,
                    event_callback: PlatformInputCallbackSlot::default(),
                    native_pointer_frame: Rc::default(),
                    activate_callback: None,
                    active_status: active_status::MacWindowActiveStatus::default(),
                    active_source_callback: None,
                    visibility_observer: MacWindowVisibilityObserver::default(),
                    resize_callback: None,
                    moved_callback: None,
                    display_changed_callback: None,
                    window_state_change_callback: None,
                    mutation_callback: None,
                    mutations: MacWindowMutations::default(),
                    supports_live_mutations: matches!(
                        kind,
                        WindowKind::Normal | WindowKind::Floating
                    ),
                    should_close_callback: PlatformShouldCloseCallbackSlot::default(),
                    close_callback: None,
                    appearance_changed_callback: None,
                    input_handler: PlatformInputHandlerSlot::default(),
                    last_key_equivalent: None,
                    last_left_mouse_down_event: None,
                    pointer_button: MacPointerButton::default(),
                    external_drag: None,
                    synthetic_drag_counter: 0,
                    traffic_light_position: titlebar
                        .as_ref()
                        .and_then(|titlebar| titlebar.traffic_light_position),
                    native_titlebar_visible: true,
                    traffic_light_frames: None,
                    pre_fullscreen_traffic_light_frames: None,
                    transparent_titlebar: titlebar
                        .as_ref()
                        .is_none_or(|titlebar| titlebar.appears_transparent),
                    previous_modifiers_changed_event: None,
                    keystroke_for_do_command: None,
                    do_command_handled: None,
                    file_drop_sequence: None,
                    first_mouse: false,
                    app_owns_titlebar_drag,
                    display_topology,
                    display_topology_subscription: None,
                    observation_commit: MacWindowObservationCommitCoordinator::default(),
                    observation_effects: MacWindowSerialEffectDrain::default(),
                    renderer_geometry: MacRendererGeometry {
                        content_size: bounds.size,
                        scale_factor: display.scale_factor(),
                    },
                    renderer_geometry_initialized: false,
                    native_observation: None,
                    windowed_restore_bounds: creation.restore_bounds,
                    fullscreen_restore_bounds: creation.restore_bounds,
                    pending_fullscreen_restore_bounds: matches!(
                        creation.state,
                        MacWindowCreationState::Fullscreen
                    )
                    .then_some(creation.restore_bounds),
                    fullscreen_transition: None,
                    simple_fullscreen_state: None,
                    move_tab_to_new_window_callback: None,
                    merge_all_windows_callback: None,
                    select_next_tab_callback: None,
                    select_previous_tab_callback: None,
                    toggle_tab_bar_callback: None,
                    activated_least_once: false,
                    closed: Arc::new(AtomicBool::new(false)),
                    accesskit_adapter: None,
                    creation_facts,
                    accepts_pointer_input: creation.accepts_pointer_input,
                    activation_policy: creation.activation_policy,
                    is_resizable,
                    is_minimizable,
                    topmost: creation.topmost,
                    taskbar_visible: creation.taskbar_visible,
                    initial_presentation,
                    sheet_session: None,
                    transient_ordering_in_progress: false,
                    interaction_quiesced: Arc::new(AtomicBool::new(false)),
                    _native_resources: native_resources,
                })),
                presentation_shutdown_authority,
                false,
                None,
                appkit_frames,
            );
            let mut construction_guard = MacWindowConstructionGuard::new(&mut window);
            native_window_ownership.disarm();

            (*native_window)
                .class()
                .instance_variable(WINDOW_STATE_IVAR)
                .expect("GPUI window state ivar")
                .load_ptr::<*mut c_void>(&*native_window)
                .write(
                    Arc::into_raw(construction_guard.window.0.clone())
                        .cast_mut()
                        .cast(),
                );
            (*native_view)
                .class()
                .instance_variable(WINDOW_STATE_IVAR)
                .expect("GPUI view state ivar")
                .load_ptr::<*mut c_void>(&*native_view)
                .write(
                    Arc::into_raw(construction_guard.window.0.clone())
                        .cast_mut()
                        .cast(),
                );
            native_close::install(&*native_window, construction_guard.window);
            let _: () = msg_send![native_window, setDelegate: native_window];
            (&*native_window.cast::<NSWindow>()).setRestorable(true);

            if let Some(title) = titlebar
                .as_ref()
                .and_then(|t| t.title.as_ref().map(AsRef::as_ref))
            {
                construction_guard.window.set_title(title);
            }

            let _: () = msg_send![native_window, setMovable: is_movable.to_objc()];
            let _: () = msg_send![
                native_window,
                setIgnoresMouseEvents: !creation.accepts_pointer_input
            ];

            if let Some(window_min_size) = window_min_size {
                let _: () = msg_send![native_window, setContentMinSize: NSSize {
                    width: window_min_size.width.to_f64(),
                    height: window_min_size.height.to_f64(),
                }];
            }

            if titlebar.is_none_or(|titlebar| titlebar.appears_transparent) {
                let _: () = msg_send![native_window, setTitlebarAppearsTransparent: Bool::YES];
                let _: () =
                    msg_send![native_window, setTitleVisibility: NSWindowTitleVisibility::Hidden];
            }

            let _: () = msg_send![native_view, setAutoresizingMask: NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable];

            let native_view = native_view_ownership.into_autoreleased();
            content_view.addSubview(&*native_view.cast::<NSView>());
            let _: Bool = msg_send![native_window, makeFirstResponder: native_view];

            // Reapply the requested content rect after titlebar configuration. AppKit accepts an
            // outer frame here, so projecting through the live window decoration policy keeps
            // WindowBounds in client coordinates.
            let frame_rect: NSRect =
                msg_send![native_window, frameRectForContentRect: content_rect];
            let _: () = msg_send![native_window, setFrame: frame_rect, display: Bool::NO];
            if creation.state == MacWindowCreationState::Maximized {
                let visible_frame = target_screen.visibleFrame();
                let _: () = msg_send![native_window, setFrame: visible_frame, display: Bool::NO];
            }

            match kind {
                WindowKind::Normal | WindowKind::Floating => {
                    if kind == WindowKind::Floating {
                        // Let the window float keep above normal windows.
                        let _: () = msg_send![native_window, setLevel: NSFloatingWindowLevel];
                        let _: () = msg_send![native_window, setAcceptsMouseMovedEvents: Bool::YES];
                    } else {
                        let _: () = msg_send![native_window, setLevel: NSNormalWindowLevel];
                        let _: () = msg_send![native_window, setAcceptsMouseMovedEvents: Bool::NO];
                        add_mouse_tracking_area(&*native_view.cast::<NSView>());
                    }

                    if let Some(tabbing_identifier) = tabbing_identifier {
                        let tabbing_id = ns_string(tabbing_identifier.as_str());
                        let _: () = msg_send![native_window, setTabbingIdentifier: tabbing_id];
                    } else {
                        let _: () = msg_send![native_window, setTabbingIdentifier:ptr::null_mut::<AnyObject>()];
                    }
                }
                WindowKind::PopUp => {
                    add_mouse_tracking_area(&*native_view.cast::<NSView>());

                    let _: () = msg_send![native_window, setLevel: NSPopUpWindowLevel];
                    let _: () = msg_send![
                        native_window,
                        setAnimationBehavior: NSWindowAnimationBehavior::UtilityWindow
                    ];
                    let _: () = msg_send![native_window, setCollectionBehavior: NSWindowCollectionBehavior::CanJoinAllSpaces
                            | NSWindowCollectionBehavior::FullScreenAuxiliary];
                }
                WindowKind::Dialog => {}
                WindowKind::AnchoredPopup(_) => return Err(PopupNotSupportedError.into()),
            }

            let observation_committed = {
                let mut window_state = construction_guard.window.0.lock();
                let committed = window_state.refresh_native_observation();
                if committed {
                    let observation = window_state.committed_native_observation();
                    window_state.update_renderer_geometry(observation.renderer_geometry());
                    window_state.move_traffic_light();
                }
                committed
            };
            if !observation_committed {
                drop(construction_guard);
                return Err(anyhow!(
                    "AppKit did not provide a coherent initial client-geometry observation"
                ));
            }
            if let Err(error) = subscribe_window_to_display_topology(&construction_guard.window.0) {
                drop(construction_guard);
                return Err(anyhow!(
                    "cannot subscribe the macOS window to display publications: {error}"
                ));
            }

            let registration = match window_registry
                .register(construction_guard.window, transient_owner.as_ref())
            {
                Ok(registration) => registration,
                Err(error) => {
                    drop(construction_guard);
                    return Err(error);
                }
            };
            construction_guard.window.3 = Some(registration);

            construction_guard.disarm();
            drop(construction_guard);
            Ok(window)
        })
    }

    pub fn active_window() -> Option<AnyWindowHandle> {
        unsafe {
            let app = NSApplication::sharedApplication(crate::macos::main_thread_marker()?);
            let main_window: *mut AnyObject = msg_send![&*app, mainWindow];
            if main_window.is_null() {
                return None;
            }

            if is_gpui_window(main_window) {
                let handle = get_window_state(&*main_window).lock().handle;
                Some(handle)
            } else {
                None
            }
        }
    }

    pub fn focused_window() -> Option<AnyWindowHandle> {
        unsafe {
            let app = NSApplication::sharedApplication(crate::macos::main_thread_marker()?);
            let key_window: *mut AnyObject = msg_send![&*app, keyWindow];
            if key_window.is_null() {
                return None;
            }

            if is_gpui_window(key_window) {
                let handle = get_window_state(&*key_window).lock().handle;
                Some(handle)
            } else {
                None
            }
        }
    }

    pub fn hovered_window() -> PlatformHoveredWindow {
        hover::hovered_window()
    }

    pub fn ordered_windows() -> Vec<AnyWindowHandle> {
        unsafe {
            let mut window_handles = Vec::new();
            for window in visible_app_windows_front_to_back() {
                if is_gpui_window(window) {
                    let state = get_window_state(&*window);
                    let state = state.lock();
                    if !state.is_closed() {
                        window_handles.push(state.handle);
                    }
                }
            }

            window_handles
        }
    }

    pub fn get_user_tabbing_preference() -> Option<UserTabbingPreference> {
        unsafe {
            let defaults = NSUserDefaults::standardUserDefaults();
            let domain = ns_string("NSGlobalDomain");
            let key = ns_string("AppleWindowTabbingMode");

            let dict: *mut AnyObject = msg_send![&*defaults, persistentDomainForName: domain];
            let value: *mut AnyObject = if !dict.is_null() {
                msg_send![dict, objectForKey: key]
            } else {
                ptr::null_mut::<AnyObject>()
            };

            let value_str = if !value.is_null() {
                CStr::from_ptr(msg_send![value, UTF8String]).to_string_lossy()
            } else {
                "".into()
            };

            match value_str.as_ref() {
                "manual" => Some(UserTabbingPreference::Never),
                "always" => Some(UserTabbingPreference::Always),
                _ => Some(UserTabbingPreference::InFullScreen),
            }
        }
    }
}

fn subscribe_window_to_display_topology(window_state: &Arc<Mutex<MacWindowState>>) -> Result<()> {
    let (display_topology, observed_generation) = {
        let state = window_state.lock();
        (
            state.display_topology.clone(),
            state.committed_native_observation().topology_generation,
        )
    };
    let weak_window_state = Arc::downgrade(window_state);
    let listener = Arc::new(move |generation| {
        let Some(window_state) = weak_window_state.upgrade() else {
            return;
        };
        request_window_observation_commit(&window_state, generation, None, false);
    }) as Arc<dyn Fn(u64) + Send + Sync>;
    let subscription = display_topology.subscribe_publications(observed_generation, listener)?;
    let mut state = window_state.lock();
    if !state.is_closed() {
        state.display_topology_subscription = Some(subscription);
    }
    Ok(())
}

#[derive(Clone)]
struct MacWindowObservationCommitJob {
    window_state: Weak<Mutex<MacWindowState>>,
    job_epoch: u64,
}

fn enqueue_window_observation_commit_job(job: MacWindowObservationCommitJob, delay: Duration) {
    let queue = DispatchQueue::main();
    if delay.is_zero() {
        queue.exec_async(move || complete_window_observation_commit_job(job));
        return;
    }

    let delay_nanos = i64::try_from(delay.as_nanos())
        .expect("macOS window observation retry delay must fit in dispatch time");
    let when = DispatchTime::NOW.time(delay_nanos);
    let fallback_job = job.clone();
    if let Err(error) = queue.after(when, move || complete_window_observation_commit_job(job)) {
        log::error!("cannot schedule macOS window observation retry: {error:?}");
        queue.exec_async(move || complete_window_observation_commit_job(fallback_job));
    }
}

fn complete_window_observation_commit_job(job: MacWindowObservationCommitJob) {
    let Some(window_state) = job.window_state.upgrade() else {
        return;
    };
    let job_is_current = {
        let state = window_state.lock();
        !state.is_closed()
            && state
                .observation_commit
                .target_for_job(job.job_epoch)
                .is_some()
    };
    if !job_is_current {
        return;
    }

    complete_window_observation_commit(&window_state, job.job_epoch);
}

fn request_window_observation_commit(
    window_state: &Arc<Mutex<MacWindowState>>,
    target_generation: u64,
    event: Option<MacWindowPendingObservationEvent>,
    attempt_immediately: bool,
) {
    let job_epoch = {
        let mut state = window_state.lock();
        if state.is_closed() {
            return;
        }
        state.observation_commit.request(target_generation, event)
    };
    let Some(job_epoch) = job_epoch else {
        return;
    };

    if attempt_immediately {
        complete_window_observation_commit(window_state, job_epoch);
    } else {
        enqueue_window_observation_commit_job(
            MacWindowObservationCommitJob {
                window_state: Arc::downgrade(window_state),
                job_epoch,
            },
            Duration::ZERO,
        );
    }
}

fn request_window_observation_commit_for_retained_topology(
    window_state: &Arc<Mutex<MacWindowState>>,
    event: Option<MacWindowPendingObservationEvent>,
    attempt_immediately: bool,
) {
    let target_generation = {
        let state = window_state.lock();
        if state.is_closed() {
            return;
        }
        state.observation_target_generation()
    };
    request_window_observation_commit(window_state, target_generation, event, attempt_immediately);
}

enum MacWindowObservationCommitOutcome {
    Committed { should_drain_effects: bool },
    Retry { delay: Duration },
    Paused,
}

fn complete_window_observation_commit(window_state: &Arc<Mutex<MacWindowState>>, job_epoch: u64) {
    let outcome = {
        let mut state = window_state.lock();
        if state.is_closed() {
            state.observation_commit.cancel();
            return;
        }
        let Some(target_generation) = state.observation_commit.target_for_job(job_epoch) else {
            return;
        };

        match state.native_observation_for_generation(target_generation) {
            Ok(observation) => {
                let Some(events) = state
                    .observation_commit
                    .commit(job_epoch, observation.topology_generation)
                else {
                    return;
                };
                // Commit ownership and effect publication are atomic under the window lock, so a
                // newer native event cannot publish effects ahead of this committed batch.
                MacWindowObservationCommitOutcome::Committed {
                    should_drain_effects: enqueue_window_observation_effect_batches(
                        &mut state,
                        events.into_effect_batches(observation),
                    ),
                }
            }
            Err(MacWindowNativeObservationRefreshFailure::UnstableNativeSample) => {
                // A delay only spaces repeated native reads; it never decides success or failure.
                let Some(delay) = state.observation_commit.retry_delay(job_epoch) else {
                    return;
                };
                MacWindowObservationCommitOutcome::Retry { delay }
            }
            Err(
                MacWindowNativeObservationRefreshFailure::AwaitTopologyPublication
                | MacWindowNativeObservationRefreshFailure::AwaitFullscreenTerminal,
            ) => {
                state.observation_commit.pause(job_epoch);
                MacWindowObservationCommitOutcome::Paused
            }
        }
    };

    match outcome {
        MacWindowObservationCommitOutcome::Committed {
            should_drain_effects,
        } => {
            if should_drain_effects {
                drain_window_observation_effects(window_state);
            }
        }
        MacWindowObservationCommitOutcome::Retry { delay } => {
            enqueue_window_observation_commit_job(
                MacWindowObservationCommitJob {
                    window_state: Arc::downgrade(window_state),
                    job_epoch,
                },
                delay,
            );
        }
        MacWindowObservationCommitOutcome::Paused => {}
    }
}

fn enqueue_window_observation_effect_batches(
    state: &mut MacWindowState,
    batches: impl IntoIterator<Item = MacWindowObservationEffectBatch>,
) -> bool {
    let mut should_drain = false;
    for batch in batches {
        should_drain |= state.observation_effects.enqueue(batch);
    }
    should_drain
}

fn drain_window_observation_effects(window_state: &Arc<Mutex<MacWindowState>>) {
    let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
    loop {
        let batch = {
            let mut state = window_state.lock();
            if state.is_closed() {
                state.observation_effects.cancel();
                None
            } else {
                state.observation_effects.pop_next()
            }
        };
        let Some(batch) = batch else {
            break;
        };
        let delivery = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            deliver_window_observation_effect_batch(window_state, batch, &mut panic_boundary);
        }));
        if let Err(panic) = delivery {
            // User callbacks are isolated individually below. Retain an unexpected internal panic
            // as well, then continue every older and reentrant batch owned by this serial drain.
            panic_boundary.retain(panic);
        }
    }

    panic_boundary.isolate_at_native_boundary("a macOS window observation effect");
}

fn deliver_window_observation_effect_batch(
    window_state: &Arc<Mutex<MacWindowState>>,
    batch: MacWindowObservationEffectBatch,
    panic_boundary: &mut MacWindowCallbackPanicBoundary,
) {
    let (changes, stale_frame, facts) = {
        let mut state = window_state.lock();
        if state.is_closed() {
            return;
        }
        let changes = state.apply_native_observation(batch.observation);
        if matches!(
            batch.event.map(|event| event.kind),
            Some(MacWindowObservationEvent::Fullscreen(_) | MacWindowObservationEvent::State(_))
        ) {
            state.move_traffic_light();
        }
        let facts = state.platform_facts_for_observation(batch.observation);
        (changes, deferred_frame::take_stale(&mut state), facts)
    };
    deferred_frame::complete(stale_frame, PlatformWindowPresentOutcome::RepaintRequired);

    if changes.display_changed {
        report_window_display_changed(window_state);
    }
    if changes.renderer_geometry_changed {
        panic_boundary.deliver(|| notify_window_resize(window_state));
    }
    if changes.moved
        || matches!(
            batch.event.map(|event| event.kind),
            Some(MacWindowObservationEvent::Moved)
        )
    {
        panic_boundary.deliver(|| notify_window_moved(window_state));
    }

    let Some(event) = batch.event else {
        if changes.state_changed {
            panic_boundary.deliver(|| notify_window_state_changed(window_state));
        }
        return;
    };
    match event.kind {
        MacWindowObservationEvent::Active(active_event) => {
            deliver_window_active_event(
                window_state,
                active_event,
                batch.observation.is_active,
                event.is_latest_active,
                event.active_generation,
                event.active_source,
                event.signal_at,
                panic_boundary,
            );
            if changes.state_changed {
                panic_boundary.deliver(|| notify_window_state_changed(window_state));
            }
        }
        MacWindowObservationEvent::Fullscreen(terminal) => {
            if batch.observation.is_fullscreen == terminal.is_fullscreen() {
                panic_boundary.deliver(|| notify_window_state_changed(window_state));
            } else {
                log::warn!(
                    "discarding macOS fullscreen terminal {terminal:?} without a matching complete observation"
                );
                if changes.state_changed {
                    panic_boundary.deliver(|| notify_window_state_changed(window_state));
                }
            }
        }
        MacWindowObservationEvent::State(state_event) => {
            let observation_matches = batch.observation.state_expectation() == state_event.expected;
            let should_notify = match state_event.source {
                MacWindowStateEventSource::Resized => changes.minimized_or_maximized_changed,
                MacWindowStateEventSource::Miniaturized
                | MacWindowStateEventSource::Deminiaturized => observation_matches,
            };
            if should_notify && observation_matches {
                panic_boundary.deliver(|| notify_window_state_changed(window_state));
            } else if !observation_matches {
                log::warn!(
                    "discarding macOS window-state edge {:?} without a matching complete observation",
                    state_event.source
                );
                if changes.state_changed {
                    panic_boundary.deliver(|| notify_window_state_changed(window_state));
                }
            }
        }
        MacWindowObservationEvent::Moved => {
            if changes.state_changed {
                panic_boundary.deliver(|| notify_window_state_changed(window_state));
            }
        }
        MacWindowObservationEvent::Mutation {
            domain,
            generation,
            terminal,
        } => {
            if changes.state_changed {
                panic_boundary.deliver(|| notify_window_state_changed(window_state));
            }
            physical_placement::deliver_mutation_observation(
                window_state,
                domain,
                generation,
                terminal,
                facts,
                panic_boundary,
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacRequestFrameDeliveryMode {
    DisplayTransaction,
    DisplayLinkTick,
    LocalSchedule,
}

#[derive(Default)]
struct MacDisplayTransactionFrameDepth(usize);

impl MacDisplayTransactionFrameDepth {
    fn enter(&mut self) -> bool {
        let is_outermost = self.0 == 0;
        self.0 = self
            .0
            .checked_add(1)
            .expect("macOS display-transaction frame depth overflowed");
        is_outermost
    }

    fn leave(&mut self) -> bool {
        assert!(
            self.0 > 0,
            "macOS display-transaction frame depth underflowed"
        );
        self.0 -= 1;
        self.0 == 0
    }
}

impl MacRequestFrameDeliveryMode {
    fn uses_display_transaction(self) -> bool {
        matches!(self, Self::DisplayTransaction)
    }
}

fn deliver_window_request_frame(
    window_state: &Arc<Mutex<MacWindowState>>,
    mode: MacRequestFrameDeliveryMode,
    options: RequestFrameOptions,
    panic_boundary: &mut MacWindowCallbackPanicBoundary,
) {
    let callback = {
        let mut state = window_state.lock();
        if state.is_closed() || state.renderer.presentation_shutdown_active() {
            return;
        }
        let Some(callback) = state.request_frame_callback.clone() else {
            return;
        };
        if mode.uses_display_transaction() && state.display_transaction_frame_depth.enter() {
            if let Some(layer) = wgpu_surface::layer(state.native_view()) {
                layer.setPresentsWithTransaction(true);
            }
            state.stop_display_link();
        }
        callback
    };

    panic_boundary.deliver(|| deferred_frame::present(window_state));
    panic_boundary.deliver(|| callback(options));
    if mode.uses_display_transaction() {
        panic_boundary.deliver(|| {
            let mut state = window_state.lock();
            let completed_outermost_frame = state.display_transaction_frame_depth.leave();
            if state.is_closed() {
                return;
            }
            if completed_outermost_frame {
                if let Some(layer) = wgpu_surface::layer(state.native_view()) {
                    layer.setPresentsWithTransaction(false);
                }
                state.start_display_link(window_state);
            }
        });
    }
    panic_boundary.deliver(|| drop(callback));
}

fn notify_window_resize(window_state: &Arc<Mutex<MacWindowState>>) {
    let (callback, content_size, scale_factor) = {
        let state = window_state.lock();
        if state.is_closed() {
            return;
        }
        let Some(callback) = state.resize_callback.clone() else {
            return;
        };
        (callback, state.content_size(), state.scale_factor())
    };
    callback(content_size, scale_factor);
}

fn notify_window_moved(window_state: &Arc<Mutex<MacWindowState>>) {
    let callback = {
        let state = window_state.lock();
        if state.is_closed() {
            return;
        }
        let Some(callback) = state.moved_callback.clone() else {
            return;
        };
        callback
    };
    callback();
}

fn report_window_display_changed(window_state: &Arc<Mutex<MacWindowState>>) {
    let weak_window_state = Arc::downgrade(window_state);
    DispatchQueue::main().exec_async(move || {
        let Some(window_state) = weak_window_state.upgrade() else {
            return;
        };
        let callback = {
            let mut state = window_state.lock();
            if state.is_closed() {
                return;
            }
            state.display_changed_callback.take()
        };
        if let Some(mut callback) = callback {
            let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
            panic_boundary.deliver(&mut callback);
            {
                let mut state = window_state.lock();
                if !state.is_closed() {
                    state.display_changed_callback.get_or_insert(callback);
                }
            }
            panic_boundary.isolate_at_native_boundary("a macOS window display-change callback");
        }
    });
}

fn notify_window_state_changed(window_state: &Arc<Mutex<MacWindowState>>) {
    let callback = {
        let state = window_state.lock();
        if state.is_closed() {
            return;
        }
        let Some(callback) = state.window_state_change_callback.clone() else {
            return;
        };
        callback
    };
    callback();
}

impl Drop for MacWindow {
    fn drop(&mut self) {
        self.dispose_native_window(false);
    }
}

fn complete_mac_initial_presentation(
    window_state: &Arc<Mutex<MacWindowState>>,
    activate: bool,
) -> bool {
    let Some(marker) = crate::macos::main_thread_marker() else {
        return false;
    };
    let (handle, native_window, presentation, activate, transient_for, window_registry) = {
        let mut state = window_state.lock();
        if state.is_closed() {
            return false;
        }
        if state.initial_presentation.completed {
            return true;
        }
        state.initial_presentation.completed = true;
        (
            state.handle,
            state.native_window,
            state.initial_presentation,
            activate
                && !state.interaction_is_quiesced()
                && state.activation_policy.accepts_activation,
            state.creation_facts.transient_for,
            state.window_registry.clone(),
        )
    };

    if !presentation.show {
        return true;
    }

    match sheet::present(window_state, activate) {
        Ok(Some(true)) => return true,
        Ok(None) => {}
        result => {
            if let Err(error) = result {
                log::debug!("cannot present macOS dialog sheet: {error}");
            }
            let mut state = window_state.lock();
            if !state.is_closed() && state.native_window == native_window {
                state.initial_presentation.completed = false;
            }
            return false;
        }
    }

    let presentation_transaction = match MacTransientPresentationTransaction::begin(
        window_state,
        native_window,
        handle,
        transient_for,
        &window_registry,
        MacTransientPresentationProof::Visible,
    ) {
        Ok(attachment) => attachment,
        Err(_) => {
            let mut state = window_state.lock();
            if !state.is_closed() && state.native_window == native_window {
                state.initial_presentation.completed = false;
            }
            return false;
        }
    };

    unsafe {
        let app = NSApplication::sharedApplication(marker);
        let main_window: *mut AnyObject = msg_send![&*app, mainWindow];
        let mut added_to_fullscreen_tab = false;

        if presentation.should_apply_automatic_tabbing()
            && !main_window.is_null()
            && main_window != native_window
        {
            let main_window_is_fullscreen = (&*main_window.cast::<NSWindow>())
                .styleMask()
                .contains(NSWindowStyleMask::FullScreen);
            let user_tabbing_preference = MacWindow::get_user_tabbing_preference()
                .unwrap_or(UserTabbingPreference::InFullScreen);
            let should_add_as_tab = user_tabbing_preference == UserTabbingPreference::Always
                || user_tabbing_preference == UserTabbingPreference::InFullScreen
                    && main_window_is_fullscreen;

            if should_add_as_tab {
                let main_window_can_tab: Bool =
                    msg_send![main_window, respondsToSelector: sel!(addTabbedWindow:ordered:)];
                let main_window_visible: Bool = msg_send![main_window, isVisible];

                let main_window_admits_tabbing = !is_gpui_window(main_window)
                    || get_window_state(&*main_window)
                        .try_lock()
                        .is_some_and(|state| state.admits_native_tabbing());

                if main_window_can_tab == Bool::YES
                    && main_window_visible == Bool::YES
                    && main_window_admits_tabbing
                {
                    let _: () = msg_send![
                        main_window,
                        addTabbedWindow: native_window,
                        ordered: NSWindowOrderingMode::Above
                    ];
                    added_to_fullscreen_tab = main_window_is_fullscreen;
                }
            }
        }

        if activate {
            let _: () =
                msg_send![native_window, makeKeyAndOrderFront: ptr::null_mut::<AnyObject>()];
        } else if !added_to_fullscreen_tab {
            let _: () = msg_send![native_window, orderFront: ptr::null_mut::<AnyObject>()];
        }

        if !presentation_transaction.commit() {
            let mut state = window_state.lock();
            if !state.is_closed() && state.native_window == native_window {
                state.initial_presentation.completed = false;
            }
            return false;
        }

        if presentation.state == MacWindowCreationState::Fullscreen {
            let _: () = msg_send![native_window, toggleFullScreen: ptr::null_mut::<AnyObject>()];
        }
    }
    true
}

fn activate_mac_window(window_state: &Arc<Mutex<MacWindowState>>) -> bool {
    let (handle, window, view, transient_for, window_registry) = {
        let state = window_state.lock();
        if state.is_closed()
            || state.interaction_is_quiesced()
            || !state.activation_policy.accepts_activation
        {
            return false;
        }
        (
            state.handle,
            state.native_window,
            state.native_view,
            state.creation_facts.transient_for,
            state.window_registry.clone(),
        )
    };

    unsafe {
        let visible: Bool = msg_send![window, isVisible];
        if !visible.as_bool() {
            let _: () = msg_send![view.as_ptr(), setNeedsDisplay: Bool::YES];
        }
    }

    match sheet::present(window_state, true) {
        Ok(Some(presented)) => return presented,
        Ok(None) => {}
        Err(error) => {
            log::debug!("cannot activate macOS dialog sheet: {error}");
            return false;
        }
    }

    let activation_transaction = match MacTransientPresentationTransaction::begin(
        window_state,
        window,
        handle,
        transient_for,
        &window_registry,
        MacTransientPresentationProof::Visible,
    ) {
        Ok(transaction) => transaction,
        Err(_) => return false,
    };
    unsafe {
        let _: () = msg_send![window, makeKeyAndOrderFront: ptr::null_mut::<AnyObject>()];
    }
    activation_transaction.commit()
}

fn reorder_mac_transient_after_native_activation(
    window_state: &Arc<Mutex<MacWindowState>>,
) -> bool {
    let (handle, native_window, transient_for, window_registry, ordering_in_progress, is_sheet) = {
        let state = window_state.lock();
        (
            state.handle,
            state.native_window,
            state.creation_facts.transient_for,
            state.window_registry.clone(),
            state.transient_ordering_in_progress,
            state.sheet_session.is_some(),
        )
    };
    if transient_for.is_none() || ordering_in_progress || is_sheet {
        return true;
    }
    let transaction = match MacTransientPresentationTransaction::begin(
        window_state,
        native_window,
        handle,
        transient_for,
        &window_registry,
        MacTransientPresentationProof::VisibleAndKey,
    ) {
        Ok(attachment) => attachment,
        Err(_) => return false,
    };
    transaction.commit()
}

fn start_mac_window_move(window_state: &Arc<Mutex<MacWindowState>>) -> bool {
    let (native_window, handle) = {
        let state = window_state.lock();
        if state.is_closed()
            || state.interaction_is_quiesced()
            || state.simple_fullscreen_state.is_some()
        {
            return false;
        }
        let Some(native_window) =
            (unsafe { Retained::retain(state.native_window.cast::<NSWindow>()) })
        else {
            return false;
        };
        (native_window, state.handle)
    };

    let window = Retained::as_ptr(&native_window).cast_mut().cast();
    unsafe {
        let app = NSApplication::sharedApplication(native_window.mtm());
        let event: *mut AnyObject = msg_send![&*app, currentEvent];
        if !native_window_matches_handle(window, handle)
            || window_state.lock().simple_fullscreen_state.is_some()
        {
            return false;
        }
        let _: () = msg_send![window, performWindowDragWithEvent: event];
    }
    true
}

fn dispatch_mac_window_command(
    window_state: &Weak<Mutex<MacWindowState>>,
    command: PlatformWindowCommand,
) -> PlatformWindowCommandOutcome {
    let Some(window_state) = window_state.upgrade() else {
        return PlatformWindowCommandOutcome::WindowClosed;
    };
    if window_state.lock().is_closed() {
        return PlatformWindowCommandOutcome::WindowClosed;
    }

    match command {
        PlatformWindowCommand::ShowSoftKeyboard
        | PlatformWindowCommand::HideSoftKeyboard
        | PlatformWindowCommand::TextInputStateChanged(_) => PlatformWindowCommandOutcome::Accepted,
        PlatformWindowCommand::CompleteInitialPresentation { activate } => {
            if complete_mac_initial_presentation(&window_state, activate) {
                PlatformWindowCommandOutcome::Accepted
            } else {
                rejected_or_closed_mac_window_command(&window_state)
            }
        }
        PlatformWindowCommand::RevealDeferredInitialPresentation { .. } => {
            PlatformWindowCommandOutcome::Rejected
        }
        PlatformWindowCommand::Activate { .. } => {
            if activate_mac_window(&window_state) {
                PlatformWindowCommandOutcome::Accepted
            } else {
                rejected_or_closed_mac_window_command(&window_state)
            }
        }
        PlatformWindowCommand::StartWindowMove => {
            if start_mac_window_move(&window_state) {
                PlatformWindowCommandOutcome::Accepted
            } else {
                rejected_or_closed_mac_window_command(&window_state)
            }
        }
        PlatformWindowCommand::RestoreNativeWindowState(state) => {
            if window_state.lock().interaction_is_quiesced() {
                return PlatformWindowCommandOutcome::Rejected;
            }
            MacWindow::borrowed_command_target(window_state.clone())
                .restore_native_window_state(&state);
            if window_state.lock().is_closed() {
                PlatformWindowCommandOutcome::WindowClosed
            } else {
                PlatformWindowCommandOutcome::Accepted
            }
        }
        PlatformWindowCommand::ToggleSimpleFullscreen => {
            if MacWindow::borrowed_command_target(window_state.clone())
                .toggle_simple_fullscreen_native()
            {
                PlatformWindowCommandOutcome::Accepted
            } else {
                rejected_or_closed_mac_window_command(&window_state)
            }
        }
        PlatformWindowCommand::ShowWindowMenu(_) | PlatformWindowCommand::StartWindowResize(_) => {
            PlatformWindowCommandOutcome::Rejected
        }
    }
}

fn rejected_or_closed_mac_window_command(
    window_state: &Arc<Mutex<MacWindowState>>,
) -> PlatformWindowCommandOutcome {
    if window_state.lock().is_closed() {
        PlatformWindowCommandOutcome::WindowClosed
    } else {
        PlatformWindowCommandOutcome::Rejected
    }
}

impl PlatformWindow for MacWindow {
    fn command_dispatcher(&self) -> PlatformWindowCommandDispatcher {
        let window_state = Arc::downgrade(&self.0);
        let pointer_window = window_state.clone();
        PlatformWindowCommandDispatcher::new_with_pointer_capture_release(
            move |command| dispatch_mac_window_command(&window_state, command),
            move |_| {
                let generation = pointer_window
                    .upgrade()
                    .map(|state| state.lock().pointer_button.generation());
                let pointer_window = pointer_window.clone();
                PreparedPlatformPointerCaptureRelease::new(move || {
                    let Some(state) = pointer_window.upgrade() else {
                        return PlatformPointerCaptureReleaseOutcome::NativeWindowTerminal;
                    };
                    let mut state = state.lock();
                    if state.is_closed() {
                        return PlatformPointerCaptureReleaseOutcome::NativeWindowTerminal;
                    }
                    if generation.is_some_and(|generation| {
                        state.pointer_button.cancel_generation(generation)
                    }) {
                        state.native_pointer_frame.invalidate();
                        state.synthetic_drag_counter += 1;
                        state.last_left_mouse_down_event = None;
                    }
                    PlatformPointerCaptureReleaseOutcome::Released
                })
            },
        )
    }

    fn interaction_quiescence(&self) -> PlatformWindowInteractionQuiescence {
        let target = {
            let state = self.0.lock();
            unsafe {
                Rc::new(MacWindowInteractionQuiescenceTarget::new(
                    state.native_window,
                    Arc::downgrade(&self.0),
                    state.interaction_quiesced.clone(),
                ))
            }
        };
        PlatformWindowInteractionQuiescence::new(move || target.revoke())
    }

    fn prepare_presentation_shutdown(
        &self,
        shutdown: WindowPresentationShutdownTicket,
    ) -> PreparedPlatformPresentationShutdown {
        // The prepared shutdown owns the native state until it has detached the
        // AppKit layer and drained the last WGPU submission. A weak
        // reference would allow a shutdown fallback to acknowledge quiescence
        // without proving either condition.
        let window_state = self.0.clone();
        let shutdown = self
            .1
            .lock()
            .claim(shutdown)
            .expect("a platform-window shutdown ticket must match its native window");
        let deferred_frame = self.0.lock().deferred_frame.take();
        deferred_frame::complete(deferred_frame, PlatformWindowPresentOutcome::Rejected);
        PreparedPlatformPresentationShutdown::new(shutdown, move |shutdown| {
            quiesce_presentation_surface(&window_state, shutdown)
        })
    }

    fn retire_native_window(
        &self,
        shutdown: &WindowPresentationShutdownTicket,
    ) -> PlatformNativeWindowRetirementOutcome {
        let Some(state) = self.0.try_lock() else {
            return PlatformNativeWindowRetirementOutcome::Rejected;
        };
        if shutdown.snapshot().window_id() != state.handle.window_id() {
            PlatformNativeWindowRetirementOutcome::Rejected
        } else if !state.renderer.is_quiesced_for(shutdown) {
            PlatformNativeWindowRetirementOutcome::Rejected
        } else if state.is_closed() {
            PlatformNativeWindowRetirementOutcome::NativeWindowTerminal
        } else {
            PlatformNativeWindowRetirementOutcome::Accepted
        }
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.0.as_ref().lock().bounds()
    }

    fn physical_geometry(&self) -> Option<PlatformWindowPhysicalGeometry> {
        self.0
            .lock()
            .committed_native_observation()
            .physical_geometry
    }

    fn native_pointer_physical_frame(&self) -> Option<PlatformNativePointerPhysicalFrame> {
        let state = self.0.lock();
        if state.is_closed() || state.interaction_is_quiesced() {
            None
        } else {
            state.native_pointer_frame.current()
        }
    }

    fn physical_placement_for_outer_bounds(
        &self,
        bounds: Bounds<DevicePixels>,
    ) -> Option<WindowPhysicalPlacementRequest> {
        physical_placement::request_for_outer_bounds(&self.0, bounds)
    }

    fn map_window(&mut self) -> anyhow::Result<()> {
        let mut state = self.0.lock();
        if !state.initial_presentation.mapped {
            state.initial_presentation.mapped = true;
        }
        Ok(())
    }

    fn window_bounds(&self) -> WindowBounds {
        self.0.as_ref().lock().window_bounds()
    }

    fn is_maximized(&self) -> bool {
        self.0.as_ref().lock().is_maximized()
    }

    fn is_minimized(&self) -> bool {
        self.0
            .as_ref()
            .lock()
            .committed_native_observation()
            .is_minimized
    }

    fn accepts_pointer_input(&self) -> bool {
        let state = self.0.lock();
        !state.interaction_is_quiesced() && state.accepts_pointer_input
    }

    fn creation_facts(&self) -> WindowCreationFacts {
        self.0.as_ref().lock().creation_facts.clone()
    }

    fn is_visible(&self) -> bool {
        self.0.as_ref().lock().native_window().isVisible()
    }

    fn visibility(&self) -> WindowVisibility {
        window_visibility(&self.0.lock())
    }

    fn platform_facts(&self) -> open_gpui::WindowPlatformFacts {
        let state = self.0.as_ref().lock();
        let observation = state.committed_native_observation();
        state.platform_facts_for_observation(observation)
    }

    fn prepare_window_mutation(&self, domain: WindowMutationDomain, generation: u64) {
        self.0.lock().mutations.prepare(domain, generation);
    }

    fn finish_window_mutation_without_observation(
        &self,
        domain: WindowMutationDomain,
        generation: u64,
        _terminal: PlatformWindowMutationUnobservedTerminal,
    ) {
        self.0.lock().mutations.retire(domain, generation);
    }

    fn invalidate_window_mutation(&self, domain: WindowMutationDomain) {
        self.0.lock().mutations.invalidate(domain);
    }

    fn request_window_mutation(
        &mut self,
        generation: u64,
        request: WindowMutationRequest,
    ) -> PlatformWindowDispatch {
        physical_placement::queue_mutation(&self.0, generation, request)
    }

    fn on_window_mutation_observation(
        &self,
        callback: Box<dyn Fn(PlatformWindowMutationObservation)>,
    ) {
        let mut state = self.0.lock();
        if !state.is_closed() {
            state.mutation_callback = Some(Rc::from(callback));
        }
    }

    fn content_size(&self) -> Size<Pixels> {
        self.0.as_ref().lock().content_size()
    }

    fn merge_all_windows(&self) {
        let (window_state, executor) = {
            let state = self.0.lock();
            if !state.admits_native_tabbing() {
                return;
            }
            (Arc::downgrade(&self.0), state.foreground_executor.clone())
        };
        executor
            .spawn(async move {
                let Some(window_state) = window_state.upgrade() else {
                    return;
                };
                let native_window = {
                    let state = window_state.lock();
                    if !state.admits_native_tabbing() {
                        return;
                    }
                    state.native_window
                };
                unsafe {
                    let _: () =
                        msg_send![native_window, mergeAllWindows:ptr::null_mut::<AnyObject>()];
                }
            })
            .detach();
    }

    fn move_tab_to_new_window(&self) {
        let (window_state, executor) = {
            let state = self.0.lock();
            if !state.admits_native_tabbing() {
                return;
            }
            (Arc::downgrade(&self.0), state.foreground_executor.clone())
        };
        executor
            .spawn(async move {
                let Some(window_state) = window_state.upgrade() else {
                    return;
                };
                let native_window = {
                    let state = window_state.lock();
                    if !state.admits_native_tabbing() {
                        return;
                    }
                    state.native_window
                };
                unsafe {
                    let _: () = msg_send![native_window, moveTabToNewWindow:ptr::null_mut::<AnyObject>()];
                }

                let state = window_state.lock();
                if !state.admits_native_tabbing() {
                    return;
                }
                let native_window = state.native_window;
                drop(state);
                unsafe {
                    let _: () = msg_send![native_window, makeKeyAndOrderFront: ptr::null_mut::<AnyObject>()];
                }
            })
            .detach();
    }

    fn toggle_window_tab_overview(&self) {
        let native_window = {
            let state = self.0.lock();
            if !state.admits_native_tabbing() {
                return;
            }
            state.native_window
        };
        unsafe {
            let _: () = msg_send![native_window, toggleTabOverview:ptr::null_mut::<AnyObject>()];
        }
    }

    fn set_tabbing_identifier(&self, tabbing_identifier: Option<String>) {
        let native_window = {
            let state = self.0.lock();
            if !state.admits_native_tabbing() {
                return;
            }
            state.native_window
        };
        unsafe {
            if tabbing_identifier.is_some() {
                let () = msg_send![class!(NSWindow), setAllowsAutomaticWindowTabbing: Bool::YES];
            } else {
                let () = msg_send![class!(NSWindow), setAllowsAutomaticWindowTabbing: Bool::NO];
            }

            if let Some(tabbing_identifier) = tabbing_identifier {
                let tabbing_id = ns_string(tabbing_identifier.as_str());
                let _: () = msg_send![native_window, setTabbingIdentifier: tabbing_id];
            } else {
                let _: () =
                    msg_send![native_window, setTabbingIdentifier:ptr::null_mut::<AnyObject>()];
            }
        }
    }

    fn native_window_state(&self) -> Option<Vec<u8>> {
        let (native_window, handle) = {
            let state = self.0.lock();
            if state.is_closed()
                || state.is_fullscreen()
                || state.fullscreen_transition.is_some()
                || state.pending_fullscreen_restore_bounds.is_some()
                || state.simple_fullscreen_state.is_some()
            {
                return None;
            }
            (
                unsafe { Retained::retain(state.native_window.cast::<NSWindow>()) }?,
                state.handle,
            )
        };
        let native_id = Retained::as_ptr(&native_window).cast_mut().cast();
        if native_window
            .styleMask()
            .contains(objc2_app_kit::NSWindowStyleMask::FullScreen)
        {
            return None;
        }
        // SAFETY: `native_window` is retained for the duration of archiving, and the
        // selectors below are AppKit/Foundation methods sent with their documented signatures. The
        // archived bytes are copied into an owned `Vec` before the objects we allocated are
        // released, so no pointer into Objective-C memory escapes this block.
        unsafe {
            let archiver: Allocated<NSKeyedArchiver> =
                objc2::msg_send![objc2::class!(NSKeyedArchiver), alloc];
            let archiver: Option<Retained<NSKeyedArchiver>> =
                objc2::msg_send![archiver, initRequiringSecureCoding: true];
            let Some(archiver) = archiver else {
                log::warn!("failed to create an archiver for the native window state");
                return None;
            };
            let delegate: Retained<AnyObject> =
                objc2::msg_send![WINDOW_STATE_ARCHIVER_DELEGATE_CLASS, new];
            if !native_window_is_exact_live_handle(native_id, handle) {
                return None;
            }
            let _: () = objc2::msg_send![&*archiver, setDelegate: &*delegate];
            native_window.encodeRestorableStateWithCoder(&archiver);
            archiver.finishEncoding();
            // The archiver holds a weak reference to its delegate; clear it before the delegate
            // is released below.
            let _: () = objc2::msg_send![&*archiver, setDelegate: ptr::null_mut::<AnyObject>()];

            let data: Option<Retained<NSData>> = objc2::msg_send![&*archiver, encodedData];
            let Some(data) = data else {
                log::warn!("the archiver produced no data for the native window state");
                return None;
            };
            if !native_window_is_exact_live_handle(native_id, handle) {
                return None;
            }
            Some(data.to_vec())
        }
    }

    fn restore_native_window_state(&self, state: &[u8]) {
        if state.is_empty() {
            return;
        }
        let (native_window, handle) = {
            let window_state = self.0.lock();
            if window_state.is_closed() || window_state.interaction_is_quiesced() {
                return;
            }
            let Some(native_window) =
                (unsafe { Retained::retain(window_state.native_window.cast::<NSWindow>()) })
            else {
                return;
            };
            (native_window, window_state.handle)
        };
        let native_id = Retained::as_ptr(&native_window).cast_mut().cast();
        // SAFETY: `native_window` is retained for the duration of restoration. The NSData,
        // NSKeyedUnarchiver and `restoreStateWithCoder:` selectors are sent with their documented
        // signatures, and the `NSData` owns a copy of `state` throughout this synchronous call.
        unsafe {
            let data = NSData::with_bytes(state);

            // On macOS < 15 the `NSWindowRestoresWorkspaceAtLaunch` user default controls whether
            // the window is restored to its original Space. On macOS 15+ that default is broken
            // (FB15644170), and the `_windowRestorationOptions` override on our unarchiver subclass
            // handles it instead.
            if !is_macos_version_at_least(NSOperatingSystemVersion {
                majorVersion: 15,
                minorVersion: 0,
                patchVersion: 0,
            }) {
                RESTORES_WORKSPACE_AT_LAUNCH_DEFAULT.call_once(|| {
                    let defaults = NSUserDefaults::standardUserDefaults();
                    let key = NSString::from_str("NSWindowRestoresWorkspaceAtLaunch");
                    let yes_value = NSNumber::new_bool(true);
                    let dict =
                        NSDictionary::<NSString, AnyObject>::from_slices(&[&*key], &[&*yes_value]);
                    defaults.registerDefaults(&dict);
                });
            }

            let unarchiver: Allocated<NSKeyedUnarchiver> =
                objc2::msg_send![&*WINDOW_STATE_UNARCHIVER_CLASS, alloc];
            let unarchiver: Result<Retained<NSKeyedUnarchiver>, Retained<NSError>> =
                objc2::msg_send![unarchiver, initForReadingFromData: &*data, error: _];
            let unarchiver = match unarchiver {
                Ok(unarchiver) => unarchiver,
                Err(error) => {
                    log::warn!(
                        "failed to unarchive the native window state: {}",
                        error.localizedDescription()
                    );
                    return;
                }
            };
            if !native_window_matches_handle(native_id, handle) {
                return;
            }
            native_window.restoreStateWithCoder(&unarchiver);
            if let Some(error) = unarchiver.error() {
                log::warn!(
                    "failed to restore the native window state: {}",
                    error.localizedDescription()
                );
            }
        }
    }

    fn set_native_titlebar_visibility(&self, visible: bool) {
        let mut state = self.0.lock();
        if state.is_closed() {
            return;
        }
        state.native_titlebar_visible = visible;
        state.update_native_titlebar_visibility();
    }

    fn set_traffic_light_position(&self, position: Point<Pixels>) {
        let mut state = self.0.lock();
        state.traffic_light_position = Some(position);
        state.move_traffic_light();
    }

    fn scale_factor(&self) -> f32 {
        self.0.as_ref().lock().scale_factor()
    }

    fn appearance(&self) -> WindowAppearance {
        let native_window = {
            let state = self.0.lock();
            unsafe {
                objc2::rc::Retained::retain(state.native_window.cast::<objc2::runtime::AnyObject>())
            }
        };
        let Some(native_window) = native_window else {
            return WindowAppearance::Light;
        };
        unsafe {
            let appearance: Option<objc2::rc::Retained<objc2_app_kit::NSAppearance>> =
                objc2::msg_send![&*native_window, effectiveAppearance];
            crate::macos::window_appearance::window_appearance_from_native(appearance.as_deref())
        }
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        let state = self.0.lock();
        let display = state.committed_native_observation().display;
        Some(Rc::new(display) as Rc<dyn PlatformDisplay>)
    }

    fn mouse_position(&self) -> Point<Pixels> {
        let position = self
            .0
            .lock()
            .native_window()
            .mouseLocationOutsideOfEventStream();
        convert_mouse_position(position, self.content_size().height)
    }

    fn set_cursor_style(&self, style: CursorStyle) {
        let native_window = self.0.lock().native_window;
        unsafe {
            set_native_window_cursor_style(native_window, style);
        }
    }

    fn modifiers(&self) -> Modifiers {
        unsafe {
            let modifiers: NSEventModifierFlags = msg_send![class!(NSEvent), modifierFlags];

            let control = modifiers.contains(NSEventModifierFlags::Control);
            let alt = modifiers.contains(NSEventModifierFlags::Option);
            let shift = modifiers.contains(NSEventModifierFlags::Shift);
            let command = modifiers.contains(NSEventModifierFlags::Command);
            let function = modifiers.contains(NSEventModifierFlags::Function);

            Modifiers {
                control,
                alt,
                shift,
                platform: command,
                function,
            }
        }
    }

    fn capslock(&self) -> Capslock {
        unsafe {
            let modifiers: NSEventModifierFlags = msg_send![class!(NSEvent), modifierFlags];

            Capslock {
                on: modifiers.contains(NSEventModifierFlags::CapsLock),
            }
        }
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        let input_handler_slot = {
            let lock = self.0.as_ref().lock();
            lock.input_handler.clone()
        };
        input_handler_slot.set(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        let input_handler_slot = {
            let lock = self.0.as_ref().lock();
            lock.input_handler.clone()
        };
        input_handler_slot.take()
    }

    fn take_input_handler_for_frame(&mut self) -> Option<PlatformInputHandler> {
        let slot = self.0.as_ref().lock().input_handler.clone();
        slot.take_for_frame()
    }

    fn prompt(
        &self,
        level: PromptLevel,
        msg: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
    ) -> Option<oneshot::Receiver<usize>> {
        let initial_focus_ix = answers
            .iter()
            .enumerate()
            .rev()
            .find(|(_, label)| !label.is_cancel())
            .map(|(ix, _)| ix)
            .filter(|&ix| ix > 0);

        let alert = NSAlert::new(crate::macos::main_thread_marker()?);
        alert.setAlertStyle(match level {
            PromptLevel::Critical => NSAlertStyle::Critical,
            PromptLevel::Warning => NSAlertStyle::Warning,
            PromptLevel::Info => NSAlertStyle::Informational,
        });
        let message = NSString::from_str(msg);
        alert.setMessageText(message.as_ref());

        if let Some(detail) = detail {
            let detail_text = NSString::from_str(detail);
            alert.setInformativeText(detail_text.as_ref());
        }

        let mut initial_focus_button: Option<Retained<NSButton>> = None;
        for (ix, answer) in answers.iter().enumerate() {
            let title = NSString::from_str(answer.label());
            let button = alert.addButtonWithTitle(&title);
            button.setTag(ix as NSInteger);

            if answer.is_cancel() {
                if let Some(key) = core::char::from_u32(crate::macos::events::ESCAPE_KEY as u32) {
                    let key = NSString::from_str(&key.to_string());
                    button.setKeyEquivalent(&key);
                }
            } else if Some(ix) == initial_focus_ix {
                initial_focus_button = Some(button);
            }
        }

        if let Some(button) = initial_focus_button {
            alert.window().setInitialFirstResponder(Some(&button));
        }

        let (done_tx, done_rx) = oneshot::channel();
        let done_tx = Cell::new(Some(done_tx));

        let block = RcBlock::new(move |answer: NSInteger| {
            if let Some(done_tx) = done_tx.take() {
                let _ = done_tx.send(answer.try_into().unwrap());
            }
        });

        let (native_window, handle, executor) = {
            let state = self.0.lock();
            if state.is_closed() || state.interaction_is_quiesced() {
                return None;
            }
            let native_window =
                unsafe { Retained::retain(state.native_window.cast::<NSWindow>()) }?;
            (
                native_window,
                state.handle,
                state.foreground_executor.clone(),
            )
        };
        executor
            .spawn(async move {
                let native_id = Retained::as_ptr(&native_window).cast_mut().cast();
                if unsafe { native_window_matches_handle(native_id, handle) } {
                    alert.beginSheetModalForWindow_completionHandler(&native_window, Some(&block));
                }
            })
            .detach();

        Some(done_rx)
    }

    fn request_attention(&self) {
        let (window_state, handle, executor) = {
            let state = self.0.lock();
            if state.is_closed()
                || state.interaction_is_quiesced()
                || state.committed_native_observation().is_active
            {
                return;
            }
            (
                Arc::downgrade(&self.0),
                state.handle,
                state.foreground_executor.clone(),
            )
        };
        executor
            .spawn(async move {
                let Some(window_state) = window_state.upgrade() else {
                    return;
                };
                let native_window = {
                    let state = window_state.lock();
                    if state.handle != handle
                        || state.is_closed()
                        || state.interaction_is_quiesced()
                        || state.committed_native_observation().is_active
                    {
                        return;
                    }
                    unsafe { Retained::retain(state.native_window.cast::<NSWindow>()) }
                };
                let Some(native_window) = native_window else {
                    return;
                };
                let Some(main_thread) = objc2::MainThreadMarker::new() else {
                    return;
                };
                let app = NSApplication::sharedApplication(main_thread);
                if !native_window.isKeyWindow()
                    && unsafe {
                        native_window_matches_handle(
                            Retained::as_ptr(&native_window).cast_mut().cast(),
                            handle,
                        )
                    }
                {
                    app.requestUserAttention(NSRequestUserAttentionType::InformationalRequest);
                }
            })
            .detach();
    }

    fn is_active(&self) -> bool {
        let state = self.0.lock();
        !state.interaction_is_quiesced() && state.committed_native_observation().is_active
    }

    // is_hovered is unused on macOS. See Window::is_window_hovered.
    fn is_hovered(&self) -> bool {
        false
    }

    fn set_title(&mut self, title: &str) {
        let Some(marker) = crate::macos::main_thread_marker() else {
            return;
        };
        unsafe {
            let app = NSApplication::sharedApplication(marker);
            let window = self.0.lock().native_window;
            let title = ns_string(title);
            let _: () = msg_send![&*app, changeWindowsItem:window, title:title, filename:false];
            let _: () = msg_send![window, setTitle: title];
            self.0.lock().move_traffic_light();
        }
    }

    fn get_title(&self) -> String {
        unsafe {
            let title: *mut AnyObject = msg_send![self.0.lock().native_window, title];
            if title.is_null() {
                "".to_string()
            } else {
                title.to_str().to_string()
            }
        }
    }

    fn set_app_id(&mut self, _app_id: &str) {}

    fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        let mut this = self.0.as_ref().lock();
        if this.is_closed() {
            return;
        }
        let requested = MacWindowBackgroundProjection::new(background_appearance);
        let content = if requested.blur_enabled {
            this.native_window().contentView()
        } else {
            None
        };
        let blur_is_attached = content.as_ref().is_some_and(|content| {
            this.blurred_view.as_ref().is_some_and(|blur_view| {
                content.subviews().indexOfObjectIdenticalTo(blur_view) != NSNotFound as NSUInteger
            })
        });
        let retired_blur = if blur_is_attached {
            None
        } else {
            this.blurred_view.take()
        };
        let new_blur = if blur_is_attached {
            None
        } else {
            content.and_then(|content| {
                let frame = content.bounds();
                let view: Allocated<NSView> = unsafe { msg_send![&*BLURRED_VIEW_CLASS, alloc] };
                let view: Option<Retained<NSView>> =
                    unsafe { msg_send![view, initWithFrame: frame] };
                view.map(|view| (content, view))
            })
        };
        let projection = if requested.blur_enabled && !blur_is_attached && new_blur.is_none() {
            MacWindowBackgroundProjection::new(WindowBackgroundAppearance::Transparent)
        } else {
            requested
        };
        this.background_appearance = projection.appearance;

        this.renderer
            .update_transparency(projection.renderer_transparent);

        this.native_window().setOpaque(projection.native_opaque);
        // Not using `+[NSColor clearColor]` to avoid broken shadow.
        let background_color = NSColor::colorWithSRGBRed_green_blue_alpha(
            0f64,
            0f64,
            0f64,
            projection.background_alpha,
        );
        this.native_window()
            .setBackgroundColor(Some(&background_color));

        if let Some(blur_view) = retired_blur {
            blur_view.removeFromSuperview();
        }
        if let Some((content, blur_view)) = new_blur {
            blur_view.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            content.addSubview_positioned_relativeTo(&blur_view, NSWindowOrderingMode::Below, None);
            this.blurred_view = Some(blur_view);
        }
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        self.0.as_ref().lock().background_appearance
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        false
    }

    fn set_edited(&mut self, edited: bool) {
        unsafe {
            let window = self.0.lock().native_window;
            msg_send![window, setDocumentEdited: edited.to_objc()]
        }

        // Changing the document edited state resets the traffic light position,
        // so we have to move it again.
        self.0.lock().move_traffic_light();
    }

    fn set_document_path(&self, path: Option<&std::path::Path>) {
        unsafe {
            let window = self.0.lock().native_window;
            let filename = path.map_or(ns_string(""), |p| ns_string(&p.to_string_lossy()));
            let _: () = msg_send![window, setRepresentedFilename: filename];
        }

        // Changing the document path state resets the traffic light position,
        // so we have to move it again.
        self.0.lock().move_traffic_light();
    }

    fn show_character_palette(&self) {
        let this = self.0.lock();
        let window = this.native_window;
        this.foreground_executor
            .spawn(async move {
                unsafe {
                    let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                    let _: () = msg_send![&*app, orderFrontCharacterPalette: window];
                }
            })
            .detach();
    }

    fn is_fullscreen(&self) -> bool {
        self.0.lock().is_fullscreen()
    }

    fn toggle_simple_fullscreen(&self) {
        self.toggle_simple_fullscreen_native();
    }

    fn is_simple_fullscreen(&self) -> bool {
        self.0.lock().simple_fullscreen_state.is_some()
    }

    fn request_frame(&self, mut options: RequestFrameOptions) {
        if options.signal_at.is_none() {
            options.signal_at = PlatformFrameSignal::capture(Instant::now);
            options.signal_source = FrameRequestSource::LocalSchedule;
        }
        if let Some(frames) = &self.4
            && frames.is_attached()
        {
            frames.request_frame(options);
            return;
        }
        let mode = if self.4.is_some() {
            MacRequestFrameDeliveryMode::DisplayTransaction
        } else {
            MacRequestFrameDeliveryMode::LocalSchedule
        };
        let window_state = Arc::downgrade(&self.0);
        DispatchQueue::main().exec_async(move || {
            let Some(window_state) = window_state.upgrade() else {
                return;
            };
            let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
            let delivery = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                deliver_window_request_frame(&window_state, mode, options, &mut panic_boundary);
            }));
            if let Err(panic) = delivery {
                panic_boundary.retain(panic);
            }
            panic_boundary.isolate_at_native_boundary("a macOS scheduled frame callback");
        });
    }

    fn on_request_frame(&self, callback: Box<dyn Fn(RequestFrameOptions)>) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.request_frame_callback = Some(Rc::from(callback));
        }
    }

    fn on_input(&self, callback: PlatformInputCallback) {
        let event_callback = {
            let lock = self.0.as_ref().lock();
            if lock.is_closed() {
                return;
            }
            lock.event_callback.clone()
        };
        event_callback.set(callback);
    }

    fn on_active_status_change(
        &self,
        callback: Box<dyn Fn(PlatformWindowActiveStatusObservation)>,
    ) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.activate_callback = Some(Rc::from(callback));
        }
    }

    fn on_active_status_source(
        &self,
        callback: Box<dyn Fn() -> Option<PlatformWindowActiveStatusSource>>,
    ) {
        let mut state = self.0.lock();
        if !state.is_closed() {
            state.active_source_callback = Some(Rc::from(callback));
        }
    }

    fn on_hover_status_change(&self, _: Box<dyn Fn(bool)>) {}

    fn on_visibility_change(&self, callback: Box<dyn FnMut(WindowVisibility)>) {
        let previous = {
            let mut state = self.0.lock();
            if state.is_closed() {
                return;
            }
            let visibility = window_visibility(&state);
            state.visibility_observer.set(visibility, callback)
        };
        drop(previous);
    }

    fn on_resize(&self, callback: Box<dyn Fn(Size<Pixels>, f32)>) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.resize_callback = Some(Rc::from(callback));
        }
    }

    fn on_moved(&self, callback: Box<dyn Fn()>) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.moved_callback = Some(Rc::from(callback));
        }
    }

    fn on_display_changed(&self, callback: Box<dyn FnMut()>) {
        let mut state = self.0.lock();
        if !state.is_closed() {
            state.display_changed_callback = Some(callback);
        }
    }

    fn on_window_state_change(&self, callback: Box<dyn Fn()>) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.window_state_change_callback = Some(Rc::from(callback));
        }
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        let should_close_callback = {
            let lock = self.0.as_ref().lock();
            if lock.is_closed() {
                return;
            }
            lock.should_close_callback.clone()
        };
        should_close_callback.set(callback);
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.0.as_ref().lock().close_callback = Some(callback);
    }

    fn on_hit_test_window_control(&self, _callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
    }

    fn on_appearance_changed(&self, callback: Box<dyn Fn()>) {
        let mut lock = self.0.lock();
        if !lock.is_closed() {
            lock.appearance_changed_callback = Some(Rc::from(callback));
        }
    }

    fn tabbed_windows(&self) -> Option<Vec<SystemWindowTab>> {
        unsafe {
            let windows: *mut AnyObject = msg_send![self.0.lock().native_window, tabbedWindows];
            if windows.is_null() {
                return None;
            }

            let count: NSUInteger = msg_send![windows, count];
            let mut result = Vec::new();
            for i in 0..count {
                let window: *mut AnyObject = msg_send![windows, objectAtIndex:i];
                if msg_send![window, isKindOfClass: WINDOW_CLASS] {
                    let handle = get_window_state(&*window).lock().handle;
                    let title: *mut AnyObject = msg_send![window, title];
                    let title = SharedString::from(title.to_str().to_string());

                    result.push(SystemWindowTab::new(title, handle));
                }
            }

            Some(result)
        }
    }

    fn tab_bar_visible(&self) -> bool {
        unsafe {
            let tab_group: *mut AnyObject = msg_send![self.0.lock().native_window, tabGroup];
            if tab_group.is_null() {
                false
            } else {
                let tab_bar_visible: Bool = msg_send![tab_group, isTabBarVisible];
                tab_bar_visible == Bool::YES
            }
        }
    }

    fn on_move_tab_to_new_window(&self, callback: Box<dyn Fn()>) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.move_tab_to_new_window_callback = Some(Rc::from(callback));
        }
    }

    fn on_merge_all_windows(&self, callback: Box<dyn Fn()>) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.merge_all_windows_callback = Some(Rc::from(callback));
        }
    }

    fn on_select_next_tab(&self, callback: Box<dyn Fn()>) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.select_next_tab_callback = Some(Rc::from(callback));
        }
    }

    fn on_select_previous_tab(&self, callback: Box<dyn Fn()>) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.select_previous_tab_callback = Some(Rc::from(callback));
        }
    }

    fn on_toggle_tab_bar(&self, callback: Box<dyn Fn()>) {
        let mut lock = self.0.as_ref().lock();
        if !lock.is_closed() {
            lock.toggle_tab_bar_callback = Some(Rc::from(callback));
        }
    }

    fn draw(&self, scene: &open_gpui::Scene) -> PlatformWindowPresentOutcome {
        self.0.lock().draw_scene(scene)
    }

    fn frame_delivery_mode(&self) -> PlatformFrameDeliveryMode {
        let state = self.0.lock();
        // An initially hidden window needs committed layout to admit activation. Metal
        // surface acquisition starts after AppKit orders the window into view.
        if state.initial_presentation.show || state.initial_presentation.completed {
            PlatformFrameDeliveryMode::Deferred
        } else {
            PlatformFrameDeliveryMode::Synchronous
        }
    }

    fn draw_with_submission(
        &self,
        scene: &open_gpui::Scene,
        submission: &PlatformFrameSubmission,
    ) -> PlatformWindowPresentOutcome {
        deferred_frame::draw(&self.0, scene, || Rc::new(scene.clone()), submission)
    }

    fn draw_shared_with_submission(
        &self,
        scene: &Rc<open_gpui::Scene>,
        submission: &PlatformFrameSubmission,
    ) -> PlatformWindowPresentOutcome {
        deferred_frame::draw(&self.0, scene, || scene.clone(), submission)
    }

    fn schedule_frame(&self) {
        if let Some(frames) = &self.4 {
            frames.wake();
        }
    }

    fn frame_waker(&self) -> Option<Rc<dyn Fn()>> {
        let frames = Rc::downgrade(self.4.as_ref()?);
        Some(Rc::new(move || {
            if let Some(frames) = frames.upgrade() {
                frames.wake();
            }
        }))
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.0.lock().renderer.sprite_atlas().clone()
    }

    fn gpu_specs(&self) -> Option<open_gpui::GpuSpecs> {
        let state = self.0.lock();
        if state.is_closed()
            || state.renderer.presentation_shutdown_active()
            || state.renderer.device_lost()
        {
            return None;
        }
        state.renderer.gpu_specs()
    }

    fn debug_state(&self) -> serde_json::Value {
        let state = self.0.lock();
        let window = state.native_window();
        let screen = window.screen();
        let frame = window.frame();
        let surface_layer = wgpu_surface::layer(state.native_view());
        let layer = surface_layer.as_ref().map(|layer| {
            let drawable_size = layer.drawableSize();
            serde_json::json!({
                "drawable_size": [drawable_size.width, drawable_size.height],
                "contents_scale": layer.contentsScale(),
            })
        });
        serde_json::json!({
            "window_number": window.windowNumber(),
            "native_close_phase": unsafe { native_close::phase(window) },
            "occlusion_state_visible": window
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible),
            "is_visible": window.isVisible(),
            "is_key_window": window.isKeyWindow(),
            "is_main_window": window.isMainWindow(),
            "is_miniaturized": window.isMiniaturized(),
            "is_on_active_space": window.isOnActiveSpace(),
            "screen_display_id": screen.as_deref().and_then(display_id_for_screen),
            "frame": [frame.origin.x, frame.origin.y, frame.size.width, frame.size.height],
            "backing_scale_factor": window.backingScaleFactor(),
            "frame_source": match &state.frame_source {
                FrameSource::AppKit(frames) => serde_json::json!({
                    "kind": "CADisplayLink",
                    "attached": frames.is_attached(),
                    "paused": frames.is_paused(),
                    "woken": frames.is_woken(),
                }),
                FrameSource::DisplayLink(Some(source)) => source.debug_state(),
                FrameSource::DisplayLink(None) => serde_json::json!({
                    "kind": "CVDisplayLink",
                    "attached": false,
                }),
            },
            "renderer": {
                "backend": "WGPU",
                "presents_with_transaction": surface_layer.is_some_and(|layer| layer.presentsWithTransaction()),
                "layer": layer,
            },
            "request_frame_callback_installed": state.request_frame_callback.is_some(),
            "last_reported_visibility": state
                .visibility_observer
                .last_reported_visibility()
                .map(|visibility| format!("{visibility:?}")),
            "activated_at_least_once": state.activated_least_once,
            "cursor": {
                "cached_style": state.cursor_style,
                "cached_visible": state.cursor_visible.load(Ordering::Relaxed),
            },
        })
    }

    fn update_ime_position(&self, _bounds: Bounds<Pixels>) {
        let executor = self.0.lock().foreground_executor.clone();
        executor
            .spawn(async move {
                unsafe {
                    let input_context: *mut AnyObject =
                        msg_send![class!(NSTextInputContext), currentInputContext];
                    if input_context.is_null() {
                        return;
                    }
                    let _: () = msg_send![input_context, invalidateCharacterCoordinates];
                }
            })
            .detach()
    }

    fn titlebar_double_click(&self) {
        let executor = {
            let state = self.0.lock();
            if state.is_closed()
                || state.interaction_is_quiesced()
                || state.simple_fullscreen_state.is_some()
            {
                return;
            }
            state.foreground_executor.clone()
        };
        let window_state = Arc::downgrade(&self.0);
        executor
            .spawn(async move {
                let Some(window_state) = window_state.upgrade() else {
                    return;
                };
                let (native_window, handle, is_resizable, is_minimizable) = {
                    let state = window_state.lock();
                    if state.is_closed()
                        || state.interaction_is_quiesced()
                        || state.simple_fullscreen_state.is_some()
                    {
                        return;
                    }
                    let Some(native_window) =
                        (unsafe { Retained::retain(state.native_window.cast::<NSWindow>()) })
                    else {
                        return;
                    };
                    (
                        native_window,
                        state.handle,
                        state.is_resizable,
                        state.is_minimizable,
                    )
                };
                let window = Retained::as_ptr(&native_window).cast_mut().cast();
                unsafe {
                    if !native_window_matches_handle(window, handle) {
                        return;
                    }
                    let defaults: *mut AnyObject =
                        msg_send![class!(NSUserDefaults), standardUserDefaults];
                    let domain = ns_string("NSGlobalDomain");
                    let key = ns_string("AppleActionOnDoubleClick");

                    let dict: *mut AnyObject = msg_send![defaults, persistentDomainForName: domain];
                    let action: *mut AnyObject = if !dict.is_null() {
                        msg_send![dict, objectForKey: key]
                    } else {
                        ptr::null_mut::<AnyObject>()
                    };

                    let action_str = if !action.is_null() {
                        CStr::from_ptr((&*action.cast::<NSString>()).UTF8String()).to_string_lossy()
                    } else {
                        "".into()
                    };

                    if !native_window_matches_handle(window, handle)
                        || window_state.lock().simple_fullscreen_state.is_some()
                    {
                        return;
                    }
                    match action_str.as_ref() {
                        "None" => {
                            // "Do Nothing" selected, so do no action
                        }
                        "Minimize" => {
                            if is_minimizable {
                                let _: () =
                                    msg_send![window, miniaturize: ptr::null_mut::<AnyObject>()];
                            }
                        }
                        "Maximize" => {
                            if is_resizable {
                                let _: () = msg_send![window, zoom: ptr::null_mut::<AnyObject>()];
                            }
                        }
                        "Fill" => {
                            if is_resizable {
                                let responds_to_zoom_fill: Bool =
                                    msg_send![window, respondsToSelector: sel!(_zoomFill:)];
                                if responds_to_zoom_fill == Bool::YES {
                                    let _: () =
                                        msg_send![window, _zoomFill: ptr::null_mut::<AnyObject>()];
                                } else {
                                    let _: () =
                                        msg_send![window, zoom: ptr::null_mut::<AnyObject>()];
                                }
                            }
                        }
                        _ => {
                            if is_resizable {
                                let _: () = msg_send![window, zoom: ptr::null_mut::<AnyObject>()];
                            }
                        }
                    }
                }
            })
            .detach();
    }

    fn can_start_external_drag(&self) -> bool {
        true
    }

    fn start_external_drag(
        &self,
        payload: &ExternalDragPayload,
        session: PlatformExternalDragSession,
    ) -> bool {
        file_drag::start_external_drag(&self.0, payload, session)
    }

    fn play_system_bell(&self) {
        NSBeep()
    }

    #[cfg(any(test, feature = "test-support"))]
    fn render_to_image(&self, scene: &open_gpui::Scene) -> Result<RgbaImage> {
        let mut this = self.0.lock();
        this.renderer.render_to_image(scene)
    }

    fn a11y_init(&self, callbacks: open_gpui::A11yCallbacks) {
        let mut lock = self.0.lock();
        let interaction_quiesced = lock.interaction_quiesced.clone();

        let activation_handler = A11yActivationHandler {
            callback: callbacks.activation,
            interaction_quiesced: interaction_quiesced.clone(),
        };
        let action_handler = A11yActionHandler {
            callback: callbacks.action,
            interaction_quiesced,
        };

        let adapter = unsafe {
            accesskit_macos::SubclassingAdapter::for_window(
                lock.native_window as *mut c_void,
                activation_handler,
                action_handler,
            )
        };

        lock.accesskit_adapter = Some(adapter);
    }

    fn a11y_tree_update(&self, tree_update: accesskit::TreeUpdate) {
        let events = {
            let mut lock = self.0.lock();
            lock.accesskit_adapter
                .as_mut()
                .and_then(|adapter| adapter.update_if_active(|| tree_update))
        };
        if let Some(events) = events {
            events.raise();
        }
    }

    fn a11y_update_window_bounds(&self) {
        // macOS handles window bounds tracking automatically via NSAccessibility.
    }
}

struct A11yActivationHandler {
    callback: Box<dyn Fn() -> Option<accesskit::TreeUpdate> + Send + 'static>,
    interaction_quiesced: Arc<AtomicBool>,
}

impl accesskit::ActivationHandler for A11yActivationHandler {
    fn request_initial_tree(&mut self) -> Option<accesskit::TreeUpdate> {
        if self.interaction_quiesced.load(Ordering::Acquire) {
            None
        } else {
            (self.callback)()
        }
    }
}

struct A11yActionHandler {
    callback: Box<dyn Fn(accesskit::ActionRequest) + Send + 'static>,
    interaction_quiesced: Arc<AtomicBool>,
}

impl accesskit::ActionHandler for A11yActionHandler {
    fn do_action(&mut self, request: accesskit::ActionRequest) {
        if !self.interaction_quiesced.load(Ordering::Acquire) {
            (self.callback)(request);
        }
    }
}

impl rwh::HasWindowHandle for MacWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        // SAFETY: The AppKitWindowHandle is a wrapper around a pointer to an NSView
        unsafe {
            Ok(rwh::WindowHandle::borrow_raw(rwh::RawWindowHandle::AppKit(
                rwh::AppKitWindowHandle::new(self.0.lock().native_view.cast()),
            )))
        }
    }
}

impl rwh::HasDisplayHandle for MacWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        Ok(rwh::DisplayHandle::appkit())
    }
}

/// Returns whether `window` is one of GPUI's managed windows.
unsafe fn is_gpui_window(window: *mut AnyObject) -> bool {
    unsafe {
        if window.is_null() {
            return false;
        }
        let is_window: Bool = msg_send![window, isKindOfClass: WINDOW_CLASS];
        let is_panel: Bool = msg_send![window, isKindOfClass: PANEL_CLASS];
        is_window.as_bool() || is_panel.as_bool()
    }
}

unsafe fn get_window_state(object: &AnyObject) -> Arc<Mutex<MacWindowState>> {
    unsafe { try_get_window_state(object) }.expect("GPUI window state initialized")
}

unsafe fn try_get_window_state(object: &AnyObject) -> Option<Arc<Mutex<MacWindowState>>> {
    unsafe {
        let raw = *object
            .class()
            .instance_variable(WINDOW_STATE_IVAR)
            .expect("GPUI window state ivar")
            .load::<*mut c_void>(object);
        let raw = raw.cast::<Mutex<MacWindowState>>();
        if raw.is_null() {
            return None;
        }
        Arc::increment_strong_count(raw);
        Some(Arc::from_raw(raw))
    }
}

unsafe fn drop_window_state(object: &AnyObject) {
    unsafe {
        let slot = object
            .class()
            .instance_variable(WINDOW_STATE_IVAR)
            .expect("GPUI window state ivar")
            .load_ptr::<*mut c_void>(object);
        let raw = slot.replace(ptr::null_mut());
        if raw.is_null() {
            return;
        }
        drop(Arc::from_raw(raw as *mut Mutex<MacWindowState>));
    }
}

unsafe fn window_callback_superclass(this: &AnyObject) -> &'static AnyClass {
    unsafe {
        let is_panel: Bool = msg_send![this, isKindOfClass: class!(NSPanel)];
        if is_panel == Bool::YES {
            class!(NSPanel)
        } else {
            class!(NSWindow)
        }
    }
}

extern "C" fn can_become_active_window(this: &AnyObject, _: Sel) -> Bool {
    unsafe {
        let raw = *this
            .class()
            .instance_variable(WINDOW_STATE_IVAR)
            .expect("GPUI window state ivar")
            .load::<*mut c_void>(this);
        if raw.is_null() {
            // AppKit may query this while initWithContentRect is still constructing the object.
            return Bool::YES;
        }
        let state = get_window_state(this);
        let state = state.lock();
        if !state.is_closed()
            && !state.interaction_is_quiesced()
            && (state.activation_policy.accepts_activation
                || state.activation_policy.focus_on_click)
        {
            Bool::YES
        } else {
            Bool::NO
        }
    }
}

extern "C" fn dealloc_window(this: &AnyObject, _: Sel) {
    unsafe {
        native_close::drop_owner(this);
        drop_window_state(this);
        let superclass = window_callback_superclass(this);
        let _: () = msg_send![super(this, superclass), dealloc];
    }
}

extern "C" fn dealloc_view(this: &AnyObject, _: Sel) {
    unsafe {
        drop(wgpu_surface::take_layer(this));
        drop_window_state(this);
        let _: () = msg_send![super(this, class!(NSView)), dealloc];
    }
}

fn add_mouse_tracking_area(native_view: &NSView) {
    let options = NSTrackingAreaOptions::MouseEnteredAndExited
        | NSTrackingAreaOptions::MouseMoved
        | NSTrackingAreaOptions::ActiveAlways
        | NSTrackingAreaOptions::InVisibleRect;

    let tracking_area = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            NSRect::ZERO,
            options,
            Some(native_view),
            None,
        )
    };
    native_view.addTrackingArea(&tracking_area);
}

/// # Safety
///
/// Must be called on the AppKit main thread.
pub(crate) unsafe fn native_cursor(style: CursorStyle) -> *mut AnyObject {
    unsafe {
        match style {
            CursorStyle::Arrow => msg_send![class!(NSCursor), arrowCursor],
            CursorStyle::IBeam => msg_send![class!(NSCursor), IBeamCursor],
            CursorStyle::Crosshair => msg_send![class!(NSCursor), crosshairCursor],
            CursorStyle::ClosedHand => msg_send![class!(NSCursor), closedHandCursor],
            CursorStyle::OpenHand => msg_send![class!(NSCursor), openHandCursor],
            CursorStyle::PointingHand => msg_send![class!(NSCursor), pointingHandCursor],
            CursorStyle::ResizeLeftRight => msg_send![class!(NSCursor), resizeLeftRightCursor],
            CursorStyle::ResizeUpDown => msg_send![class!(NSCursor), resizeUpDownCursor],
            CursorStyle::ResizeLeft => msg_send![class!(NSCursor), resizeLeftCursor],
            CursorStyle::ResizeRight => msg_send![class!(NSCursor), resizeRightCursor],
            CursorStyle::ResizeColumn => msg_send![class!(NSCursor), resizeLeftRightCursor],
            CursorStyle::ResizeRow => msg_send![class!(NSCursor), resizeUpDownCursor],
            CursorStyle::ResizeUp => msg_send![class!(NSCursor), resizeUpCursor],
            CursorStyle::ResizeDown => msg_send![class!(NSCursor), resizeDownCursor],

            // Undocumented, private class methods:
            // https://stackoverflow.com/questions/27242353/cocoa-predefined-resize-mouse-cursor
            CursorStyle::ResizeUpLeftDownRight => {
                msg_send![class!(NSCursor), _windowResizeNorthWestSouthEastCursor]
            }
            CursorStyle::ResizeUpRightDownLeft => {
                msg_send![class!(NSCursor), _windowResizeNorthEastSouthWestCursor]
            }

            CursorStyle::IBeamCursorForVerticalLayout => {
                msg_send![class!(NSCursor), IBeamCursorForVerticalLayout]
            }
            CursorStyle::OperationNotAllowed => {
                msg_send![class!(NSCursor), operationNotAllowedCursor]
            }
            CursorStyle::DragLink => msg_send![class!(NSCursor), dragLinkCursor],
            CursorStyle::DragCopy => msg_send![class!(NSCursor), dragCopyCursor],
            CursorStyle::ContextualMenu => msg_send![class!(NSCursor), contextualMenuCursor],
        }
    }
}

extern "C" fn reset_cursor_rects(this: &AnyObject, _: Sel) {
    // SAFETY: AppKit invokes cursor-rect updates on the main thread for GPUIView instances,
    // whose WINDOW_STATE_IVAR is initialized when the view is created. The cursor registered
    // below is a valid NSCursor.
    unsafe {
        let _: () = msg_send![super(this, class!(NSView)), resetCursorRects];

        let window_state = get_window_state(this);
        let cursor_style = window_state.lock().cursor_style;

        let cursor = native_cursor(cursor_style);

        let bounds: NSRect = msg_send![this, bounds];
        let _: () = msg_send![this, addCursorRect: bounds, cursor: cursor];
    }
}

extern "C" fn handle_key_equivalent(
    this: &AnyObject,
    _: Sel,
    native_event: *mut AnyObject,
) -> Bool {
    handle_key_event(this, native_event, true)
}

extern "C" fn handle_key_down(this: &AnyObject, _: Sel, native_event: *mut AnyObject) {
    handle_key_event(this, native_event, false);
}

extern "C" fn handle_key_up(this: &AnyObject, _: Sel, native_event: *mut AnyObject) {
    handle_key_event(this, native_event, false);
}

// Things to test if you're modifying this method:
//  U.S. layout:
//   - The IME consumes characters like 'j' and 'k', which makes paging through `less` in
//     the terminal behave incorrectly by default. This behavior should be patched by our
//     IME integration
//   - `alt-t` should open the tasks menu
//   - In vim mode, this keybinding should work:
//     ```
//        {
//          "context": "Editor && vim_mode == insert",
//          "bindings": {"j j": "vim::NormalBefore"}
//        }
//     ```
//     and typing 'j k' in insert mode with this keybinding should insert the two characters
//  Brazilian layout:
//   - `" space` should create an unmarked quote
//   - `" backspace` should delete the marked quote
//   - `" "`should create an unmarked quote and a second marked quote
//   - `" up` should insert a quote, unmark it, and move up one line
//   - `" cmd-down` should insert a quote, unmark it, and move to the end of the file
//   - `cmd-ctrl-space` and clicking on an emoji should type it
//  Czech (QWERTY) layout:
//   - in vim mode `option-4`  should go to end of line (same as $)
//  Japanese (Romaji) layout:
//   - type `a i left down up enter enter` should create an unmarked text "愛"
//   - In vim mode with `jj` bound to `vim::NormalBefore` in insert mode, typing 'j i' with
//     Japanese IME should produce "じ" (ji), not "jい"

/// Returns true if the current keyboard input source is a composition-based IME
/// (e.g. Japanese Hiragana, Korean, Chinese Pinyin) that produces non-ASCII output.
///
/// This checks two properties:
/// 1. The source type is `kTISTypeKeyboardInputMode` (an IME input mode, not a plain
///    keyboard layout). This excludes non-ASCII layouts like Armenian and Ukrainian
///    that map keys directly without composition.
/// 2. The source is not ASCII-capable, which excludes modes like Japanese Romaji that
///    produce ASCII characters and should allow multi-stroke keybindings like `jj`.
unsafe fn is_ime_input_source_active() -> bool {
    unsafe {
        let source = TISCopyCurrentKeyboardInputSource();
        if source.is_null() {
            return false;
        }

        let source_type =
            TISGetInputSourceProperty(source, kTISPropertyInputSourceType as *const c_void);
        let is_input_mode = !source_type.is_null()
            && CFEqual(
                source_type as CFTypeRef,
                kTISTypeKeyboardInputMode as CFTypeRef,
            ) != 0;

        let is_ascii = TISGetInputSourceProperty(
            source,
            kTISPropertyInputSourceIsASCIICapable as *const c_void,
        );
        let is_ascii_capable = !is_ascii.is_null() && CFBooleanGetValue(is_ascii as CFBooleanRef);

        CFRelease(source as CFTypeRef);

        is_input_mode && !is_ascii_capable
    }
}

extern "C" fn handle_key_event(
    this: &AnyObject,
    native_event: *mut AnyObject,
    key_equivalent: bool,
) -> Bool {
    let blocked = if key_equivalent { Bool::YES } else { Bool::NO };
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    if lock.is_closed() || lock.interaction_is_quiesced() {
        return blocked;
    }
    let _physical_frame_mask =
        MacNativePointerPhysicalFrameScope::enter(&lock.native_pointer_frame, None);

    let window_height = lock.content_size().height;
    let event = platform_input_from_native(
        unsafe { &*native_event.cast::<NSEvent>() },
        Some(window_height),
    );

    let Some(event) = event else {
        return Bool::NO;
    };

    let event_callback = lock.event_callback.clone();
    let interaction_quiesced = lock.interaction_quiesced.clone();
    let run_callback = |event: PlatformInput| -> Bool {
        if interaction_quiesced.load(Ordering::Acquire) {
            blocked
        } else {
            (!event_callback.dispatch(event).propagate).to_objc()
        }
    };

    match event {
        PlatformInput::KeyDown(key_down_event) => {
            // For certain keystrokes, macOS will first dispatch a "key equivalent" event.
            // If that event isn't handled, it will then dispatch a "key down" event. GPUI
            // makes no distinction between these two types of events, so we need to ignore
            // the "key down" event if we've already just processed its "key equivalent" version.
            if key_equivalent {
                lock.last_key_equivalent = Some(key_down_event.clone());
            } else if lock.last_key_equivalent.take().as_ref() == Some(&key_down_event) {
                return Bool::NO;
            }

            drop(lock);

            let is_composing =
                with_input_handler(this, |input_handler| input_handler.marked_text_range())
                    .flatten()
                    .is_some();

            // If we're composing, send the key to the input handler first;
            // otherwise we only send to the input handler if we don't have a matching binding.
            // The input handler may call `do_command_by_selector` if it doesn't know how to handle
            // a key. If it does so, it will return YES so we won't send the key twice.
            // We also do this for non-printing keys (like arrow keys and escape) as the IME menu
            // may need them even if there is no marked text;
            // however we skip keys with control or the input handler adds control-characters to the buffer.
            // and keys with function, as the input handler swallows them.
            // and keys with platform (Cmd), so that Cmd+key events (e.g. Cmd+`) are not
            // consumed by the IME on non-QWERTY / dead-key layouts.
            // We also send printable keys to the IME first when an IME input source (e.g. Japanese,
            // Korean, Chinese) is active and the input handler accepts text input. This prevents
            // multi-stroke keybindings like `jj` from intercepting keys that the IME should compose
            // (e.g. typing 'ji' should produce 'じ', not 'jい'). If the IME doesn't handle the key,
            // it calls `doCommandBySelector:` which routes it back to keybinding matching.
            let is_ime_printable_key = !is_composing
                && key_down_event
                    .keystroke
                    .key_char
                    .as_ref()
                    .is_some_and(|key_char| key_char.chars().all(|c| !c.is_control()))
                && !key_down_event.keystroke.modifiers.control
                && !key_down_event.keystroke.modifiers.function
                && !key_down_event.keystroke.modifiers.platform
                && unsafe { is_ime_input_source_active() }
                && with_input_handler(this, |input_handler| {
                    input_handler.query_prefers_ime_for_printable_keys()
                })
                .unwrap_or(false);

            if is_composing
                || is_ime_printable_key
                || (key_down_event.keystroke.key_char.is_none()
                    && !key_down_event.keystroke.modifiers.control
                    && !key_down_event.keystroke.modifiers.function
                    && !key_down_event.keystroke.modifiers.platform)
            {
                {
                    let mut lock = window_state.as_ref().lock();
                    lock.keystroke_for_do_command = Some(key_down_event.keystroke.clone());
                    lock.do_command_handled.take();
                    drop(lock);
                }

                if interaction_quiesced.load(Ordering::Acquire) {
                    return blocked;
                }
                let handled: Bool = unsafe {
                    let input_context: *mut AnyObject = msg_send![this, inputContext];
                    if input_context.is_null() {
                        Bool::NO
                    } else {
                        msg_send![input_context, handleEvent: native_event]
                    }
                };
                window_state.as_ref().lock().keystroke_for_do_command.take();
                if let Some(handled) = window_state.as_ref().lock().do_command_handled.take() {
                    return handled.to_objc();
                } else if handled == Bool::YES {
                    return Bool::YES;
                }

                let handled = run_callback(PlatformInput::KeyDown(key_down_event));
                return handled;
            }

            let handled = run_callback(PlatformInput::KeyDown(key_down_event.clone()));
            if handled == Bool::YES {
                return Bool::YES;
            }

            if key_down_event.is_held
                && let Some(key_char) = key_down_event.keystroke.key_char.as_ref()
            {
                let handled = with_input_handler(this, |input_handler| {
                    if input_handler.apple_press_and_hold_enabled() {
                        Bool::NO
                    } else {
                        input_handler.replace_text_in_range(None, key_char);
                        Bool::YES
                    }
                });
                if handled == Some(Bool::YES) {
                    return Bool::YES;
                }
            }

            // Don't send key equivalents to the input handler if there are key modifiers other
            // than Function key, or macOS shortcuts like cmd-` will stop working.
            if key_equivalent && key_down_event.keystroke.modifiers != Modifiers::function() {
                return Bool::NO;
            }

            if interaction_quiesced.load(Ordering::Acquire) {
                return blocked;
            }
            unsafe {
                let input_context: *mut AnyObject = msg_send![this, inputContext];
                if input_context.is_null() {
                    Bool::NO
                } else {
                    msg_send![input_context, handleEvent: native_event]
                }
            }
        }

        PlatformInput::KeyUp(_) => {
            drop(lock);
            run_callback(event)
        }

        _ => Bool::NO,
    }
}

extern "C" fn handle_view_event(this: &AnyObject, _: Sel, native_event: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    let weak_window_state = Arc::downgrade(&window_state);
    let mut lock = window_state.as_ref().lock();
    if lock.is_closed() || lock.interaction_is_quiesced() {
        return;
    }
    let _physical_frame_mask =
        MacNativePointerPhysicalFrameScope::enter(&lock.native_pointer_frame, None);
    let window_height = lock.content_size().height;
    let MacWindowState {
        pointer_button,
        first_mouse,
        ..
    } = &mut *lock;
    let event = pointer_button.input(
        unsafe { &*native_event.cast::<NSEvent>() },
        window_height,
        first_mouse,
    );

    if let Some(MacPointerInput {
        event,
        physical_pressed_button,
    }) = event
    {
        file_drag::update_left_mouse_down_event(&mut lock, native_event, &event);
        // AppKit unhides the cursor on the next mouse movement; mirror that here.
        if matches!(
            event,
            PlatformInput::MouseMove(_)
                | PlatformInput::MouseDown(_)
                | PlatformInput::MouseUp(_)
                | PlatformInput::MousePressure(_)
                | PlatformInput::MouseExited(_)
                | PlatformInput::Scroll(_)
                | PlatformInput::Pinch(_)
        ) {
            lock.cursor_visible.store(true, Ordering::Relaxed);
        }

        match &event {
            PlatformInput::MouseDown(_) => {
                drop(lock);
                unsafe {
                    let input_context: *mut AnyObject = msg_send![this, inputContext];
                    if !input_context.is_null() {
                        let _: Bool = msg_send![input_context, handleEvent: native_event];
                    }
                }
                lock = window_state.as_ref().lock();
                if lock.is_closed() || lock.interaction_is_quiesced() {
                    return;
                }
            }
            PlatformInput::MouseMove(
                event @ MouseMoveEvent {
                    pressed_button: Some(_),
                    ..
                },
            ) => {
                // Synthetic drag is used for selecting long buffer contents while buffer is being scrolled.
                // External file drag and drop is able to emit its own synthetic mouse events which will conflict
                // with these ones.
                if lock.file_drop_sequence.is_none() && lock.external_drag.is_none() {
                    lock.synthetic_drag_counter += 1;
                    let executor = lock.foreground_executor.clone();
                    executor
                        .spawn(synthetic_drag(
                            weak_window_state,
                            lock.synthetic_drag_counter,
                            event.clone(),
                            physical_pressed_button,
                            lock.background_executor.clone(),
                        ))
                        .detach();
                }
            }

            PlatformInput::MouseUp(MouseUpEvent { .. }) => {
                lock.synthetic_drag_counter += 1;
            }

            PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                modifiers,
                capslock,
            }) => {
                // Only raise modifiers changed event when they have actually changed
                if let Some(PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                    modifiers: prev_modifiers,
                    capslock: prev_capslock,
                })) = &lock.previous_modifiers_changed_event
                    && prev_modifiers == modifiers
                    && prev_capslock == capslock
                {
                    return;
                }

                lock.previous_modifiers_changed_event = Some(event.clone());
            }

            _ => {}
        }

        let event_callback = lock.event_callback.clone();
        let interaction_quiesced = lock.interaction_quiesced.clone();
        let physical_frame = physical_placement::sample_pointer_frame(
            &lock,
            unsafe { &*native_event.cast::<NSEvent>() },
            window_height,
        );
        let _physical_frame =
            MacNativePointerPhysicalFrameScope::enter(&lock.native_pointer_frame, physical_frame);
        drop(lock);
        if !interaction_quiesced.load(Ordering::Acquire) {
            event_callback.dispatch(event);
        }
    }
}

fn window_visibility(state: &MacWindowState) -> WindowVisibility {
    if state.is_closed() {
        return WindowVisibility::Hidden;
    }
    let is_visible = state
        .native_window()
        .occlusionState()
        .contains(NSWindowOcclusionState::Visible);
    if is_visible {
        WindowVisibility::Visible
    } else {
        WindowVisibility::Hidden
    }
}

fn report_visibility(window_state: &Arc<Mutex<MacWindowState>>) {
    let executor = {
        let state = window_state.lock();
        if state.is_closed() || !state.visibility_observer.is_registered() {
            return;
        }
        state.foreground_executor.clone()
    };
    let window_state = Arc::downgrade(window_state);
    executor
        .spawn(async move {
            let Some(window_state) = window_state.upgrade() else {
                return;
            };
            let (mut callback, visibility) = {
                let mut state = window_state.lock();
                if state.is_closed() {
                    return;
                }
                let visibility = window_visibility(&state);
                let Some(callback) = state.visibility_observer.take_transition(visibility) else {
                    return;
                };
                (callback, visibility)
            };
            let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
            panic_boundary.deliver(|| callback(visibility));
            let superseded = window_state.lock().visibility_observer.restore(callback);
            panic_boundary.deliver(|| drop(superseded));
            panic_boundary.isolate_at_native_boundary("a macOS window visibility callback");
            report_visibility(&window_state);
        })
        .detach();
}

extern "C" fn window_did_change_occlusion_state(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.lock();
    if lock.is_closed() {
        return;
    }
    if lock
        .native_window()
        .occlusionState()
        .contains(NSWindowOcclusionState::Visible)
    {
        lock.move_traffic_light();
        lock.start_display_link(&window_state);
    } else {
        lock.stop_display_link();
    }
    drop(lock);
    report_visibility(&window_state);
}

extern "C" fn window_did_resize(this: &AnyObject, selector: Sel, _: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    {
        let state = window_state.lock();
        if !state.native_titlebar_visible {
            state.update_native_titlebar_visibility();
        }
    }
    window_state_observation_did_change(this, selector);
}

extern "C" fn window_will_enter_fullscreen(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    lock.fullscreen_transition = Some(MacFullscreenTransition::Entering);
    lock.fullscreen_restore_bounds = lock
        .pending_fullscreen_restore_bounds
        .take()
        .unwrap_or_else(|| lock.bounds());
    lock.pre_fullscreen_traffic_light_frames = lock.traffic_light_frames;
    lock.restore_traffic_light();

    let min_version = NSOperatingSystemVersion {
        majorVersion: 15,
        minorVersion: 3,
        patchVersion: 0,
    };

    if is_macos_version_at_least(min_version) {
        unsafe {
            let _: () = msg_send![lock.native_window, setTitlebarAppearsTransparent: Bool::NO];
        }
    }
}

extern "C" fn window_will_exit_fullscreen(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    lock.fullscreen_transition = Some(MacFullscreenTransition::Exiting);

    let min_version = NSOperatingSystemVersion {
        majorVersion: 15,
        minorVersion: 3,
        patchVersion: 0,
    };

    if is_macos_version_at_least(min_version) && lock.transparent_titlebar {
        unsafe {
            let _: () = msg_send![lock.native_window, setTitlebarAppearsTransparent: Bool::YES];
        }
    }
    lock.move_traffic_light();
}

fn fullscreen_terminal_for_delegate_selector(
    selector: Sel,
) -> Option<MacFullscreenTransitionTerminal> {
    if selector == sel!(windowDidEnterFullScreen:) {
        Some(MacFullscreenTransitionTerminal::Entered)
    } else if selector == sel!(windowDidExitFullScreen:) {
        Some(MacFullscreenTransitionTerminal::Exited)
    } else if selector == sel!(windowDidFailToEnterFullScreen:) {
        Some(MacFullscreenTransitionTerminal::FailedToEnter)
    } else if selector == sel!(windowDidFailToExitFullScreen:) {
        Some(MacFullscreenTransitionTerminal::FailedToExit)
    } else {
        None
    }
}

extern "C" fn window_fullscreen_transition_did_finish(
    this: &AnyObject,
    selector: Sel,
    _: *mut AnyObject,
) {
    let Some(terminal) = fullscreen_terminal_for_delegate_selector(selector) else {
        log::error!("received an unknown macOS fullscreen terminal delegate selector");
        return;
    };
    let window_state = unsafe { get_window_state(this) };
    let (target_generation, event) = {
        let mut lock = window_state.as_ref().lock();
        if lock.is_closed() {
            return;
        }
        if !terminal.finish(&mut lock.fullscreen_transition) {
            log::debug!(
                "received unexpected macOS fullscreen terminal {terminal:?} for window {:?}",
                lock.handle.window_id()
            );
            return;
        }

        if is_macos_version_at_least(NSOperatingSystemVersion {
            majorVersion: 15,
            minorVersion: 3,
            patchVersion: 0,
        }) {
            let appears_transparent =
                terminal.titlebar_appears_transparent(lock.transparent_titlebar);
            unsafe {
                let _: () = msg_send![lock.native_window, setTitlebarAppearsTransparent: appears_transparent.to_objc()];
            }
        }

        match terminal {
            MacFullscreenTransitionTerminal::Exited
            | MacFullscreenTransitionTerminal::FailedToEnter => {
                lock.traffic_light_frames = lock.pre_fullscreen_traffic_light_frames.take();
                lock.move_traffic_light();
            }
            MacFullscreenTransitionTerminal::Entered
            | MacFullscreenTransitionTerminal::FailedToExit => {
                lock.restore_traffic_light();
            }
        }

        if !lock.native_titlebar_visible {
            lock.update_native_titlebar_visibility();
        }

        let kind = MacWindowObservationEvent::Fullscreen(terminal);
        let mut event = lock.pending_observation_event(kind);
        if event
            .observation
            .is_some_and(|observation| observation.is_fullscreen != terminal.is_fullscreen())
        {
            event.observation = None;
        }
        (lock.observation_target_generation(), event)
    };

    request_window_observation_commit(&window_state, target_generation, Some(event), true);
}

fn state_event_for_delegate_selector(selector: Sel) -> Option<MacWindowStateEventSource> {
    if selector == sel!(windowDidResize:) {
        Some(MacWindowStateEventSource::Resized)
    } else if selector == sel!(windowDidMiniaturize:) {
        Some(MacWindowStateEventSource::Miniaturized)
    } else if selector == sel!(windowDidDeminiaturize:) {
        Some(MacWindowStateEventSource::Deminiaturized)
    } else {
        None
    }
}

fn request_window_state_observation(this: &AnyObject, source: MacWindowStateEventSource) {
    let window_state = unsafe { get_window_state(this) };
    let (target_generation, event) = {
        let state = window_state.lock();
        if state.is_closed() {
            return;
        }
        let observation = state.retained_native_observation();
        let native_state = observation
            .map(MacWindowNativeObservation::state_expectation)
            .unwrap_or_else(|| state.native_state_expectation());
        let expected = source.expected_state(native_state);
        let kind = MacWindowObservationEvent::State(MacWindowStateEvent::new(source, expected));
        let observation =
            observation.filter(|observation| observation.state_expectation() == expected);
        let event = match observation {
            Some(observation) => MacWindowPendingObservationEvent::observed(kind, observation),
            None => MacWindowPendingObservationEvent::unobserved(kind),
        };
        (state.observation_target_generation(), event)
    };
    request_window_observation_commit(&window_state, target_generation, Some(event), true);
}

extern "C" fn window_state_did_change(this: &AnyObject, selector: Sel, _: *mut AnyObject) {
    window_state_observation_did_change(this, selector);
}

fn window_state_observation_did_change(this: &AnyObject, selector: Sel) {
    let Some(event) = state_event_for_delegate_selector(selector) else {
        log::error!("received an unknown macOS window-state delegate selector");
        return;
    };
    request_window_state_observation(this, event);
}

pub(crate) fn is_macos_version_at_least(version: NSOperatingSystemVersion) -> bool {
    NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(version)
}

extern "C" fn window_did_move(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    let (target_generation, event) = {
        let state = window_state.lock();
        if state.is_closed() {
            return;
        }
        (
            state.observation_target_generation(),
            state.pending_observation_event(MacWindowObservationEvent::Moved),
        )
    };
    request_window_observation_commit(&window_state, target_generation, Some(event), true);
}

// Update the window scale factor and drawable size, and call the resize callback if any.
fn update_window_scale_factor(window_state: &Arc<Mutex<MacWindowState>>) {
    request_window_observation_commit_for_retained_topology(window_state, None, true);
}

extern "C" fn window_did_change_screen(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    if lock.is_closed() {
        return;
    }
    lock.start_display_link(&window_state);
    drop(lock);
    update_window_scale_factor(&window_state);
}

fn active_event_for_delegate_selector(selector: Sel) -> Option<MacWindowActiveEvent> {
    if selector == sel!(windowDidBecomeKey:) {
        Some(MacWindowActiveEvent::BecameKey)
    } else if selector == sel!(windowDidResignKey:) {
        Some(MacWindowActiveEvent::ResignedKey)
    } else {
        None
    }
}

extern "C" fn window_did_change_key_status(this: &AnyObject, selector: Sel, _: *mut AnyObject) {
    let signal_at = PlatformFrameSignal::capture(Instant::now);
    let Some(event) = active_event_for_delegate_selector(selector) else {
        log::error!("received an unknown macOS key-status delegate selector");
        return;
    };
    let window_state = unsafe { get_window_state(this) };
    let (generation, source_callback) = {
        let mut state = window_state.lock();
        if state.is_closed() || state.interaction_is_quiesced() {
            return;
        }
        (
            state.active_status.record_native_event(),
            state.active_source_callback.clone(),
        )
    };
    let source = source_callback.and_then(|callback| callback());
    let (target_generation, event) = {
        let state = window_state.lock();
        if state.is_closed() || state.interaction_is_quiesced() {
            return;
        }
        let mut event = state.pending_observation_event(MacWindowObservationEvent::Active(event));
        event.signal_at = signal_at;
        event.active_generation = Some(generation);
        event.active_source = source;
        (state.observation_target_generation(), event)
    };
    request_window_observation_commit(&window_state, target_generation, Some(event), true);
}

fn deliver_window_active_event(
    window_state: &Arc<Mutex<MacWindowState>>,
    event: MacWindowActiveEvent,
    observed_is_active: bool,
    event_is_latest: bool,
    active_generation: Option<u64>,
    active_source: Option<PlatformWindowActiveStatusSource>,
    signal_at: Option<Instant>,
    panic_boundary: &mut MacWindowCallbackPanicBoundary,
) {
    let is_active = event.is_active();
    let lock = window_state.lock();
    if lock.is_closed() || lock.interaction_is_quiesced() {
        return;
    }

    // AppKit also unhides the cursor on activation changes, so mirror that here.
    lock.cursor_visible.store(true, Ordering::Relaxed);

    // When opening a pop-up while the application isn't active, Cocoa sends a spurious
    // `windowDidBecomeKey` message to the previous key window even though that window
    // isn't actually key. This causes a bug if the application is later activated while
    // the pop-up is still open, making it impossible to activate the previous key window
    // even if the pop-up gets closed. The only way to activate it again is to de-activate
    // the app and re-activate it, which is a pretty bad UX.
    // The following code detects the spurious event and invokes `resignKeyWindow`:
    // in theory, we're not supposed to invoke this method manually but it balances out
    // the spurious `becomeKeyWindow` event and helps us work around that bug.
    if event == MacWindowActiveEvent::BecameKey && event_is_latest && !observed_is_active {
        let native_window = lock.native_window;
        drop(lock);
        unsafe {
            let _: () = msg_send![native_window, resignKeyWindow];
        }
        return;
    }

    drop(lock);

    let a11y_events = {
        let mut lock = window_state.lock();
        if lock.interaction_is_quiesced() {
            None
        } else {
            lock.accesskit_adapter
                .as_mut()
                .and_then(|adapter| adapter.update_view_focus_state(is_active))
        }
    };
    if let Some(events) = a11y_events {
        panic_boundary.deliver(|| events.raise());
    }

    // When a window becomes active, trigger an immediate synchronous frame request to prevent
    // tab flicker when switching between windows in native tabs mode.
    //
    // This is only done on subsequent activations (not the first) to ensure the initial focus
    // path is properly established. Without this guard, the focus state would remain unset until
    // the first mouse click, causing keybindings to be non-functional.
    if event == MacWindowActiveEvent::BecameKey && is_active {
        let should_request_frame = {
            let mut lock = window_state.lock();
            if lock.is_closed() {
                return;
            }
            if lock.activated_least_once {
                true
            } else {
                lock.activated_least_once = true;
                false
            }
        };
        if should_request_frame {
            deliver_window_request_frame(
                window_state,
                MacRequestFrameDeliveryMode::DisplayTransaction,
                RequestFrameOptions {
                    signal_at,
                    signal_source: FrameRequestSource::NativeCallback,
                    ..Default::default()
                },
                panic_boundary,
            );
        }
    }

    active_status::enqueue_observation(
        window_state,
        event,
        active_generation,
        active_source,
        event_is_latest && observed_is_active,
    );
}

extern "C" fn window_should_close(this: &AnyObject, _: Sel, _: *mut AnyObject) -> Bool {
    let window_state = unsafe { get_window_state(this) };
    let should_close_callback = {
        let lock = window_state.as_ref().lock();
        if lock.is_closed() {
            return Bool::YES;
        }
        lock.should_close_callback.clone()
    };
    invoke_should_close_callback(&should_close_callback).to_objc()
}

fn invoke_should_close_callback(callback: &PlatformShouldCloseCallbackSlot) -> bool {
    let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
    let mut should_close = false;
    // Commit the answer only after invoke has restored or retired its callback checkout.
    // A panic in either the callback or that checkout's destructor must veto native close.
    panic_boundary.deliver(|| should_close = callback.invoke());
    panic_boundary.isolate_at_native_boundary("a macOS window close query");
    should_close
}

extern "C" fn close_window(this: &AnyObject, _: Sel) {
    unsafe { native_close::request(this) }
}

fn quiesce_presentation_surface(
    window_state: &Arc<Mutex<MacWindowState>>,
    shutdown: &WindowPresentationShutdownTicket,
) -> PlatformPresentationShutdownOutcome {
    let (native_view, request_frame_callback, deferred_frame) = {
        let Some(mut state) = window_state.try_lock() else {
            return PlatformPresentationShutdownOutcome::Rejected;
        };
        if shutdown.snapshot().window_id() != state.handle.window_id() {
            return PlatformPresentationShutdownOutcome::Rejected;
        }
        match state.renderer.begin_surface_shutdown(shutdown) {
            WgpuSurfaceShutdownProgress::Quiesced => {
                return PlatformPresentationShutdownOutcome::Quiesced;
            }
            WgpuSurfaceShutdownProgress::Rejected => {
                return PlatformPresentationShutdownOutcome::Rejected;
            }
            WgpuSurfaceShutdownProgress::EnteredDraining
            | WgpuSurfaceShutdownProgress::Draining => {}
        }
        let native_view = unsafe { Retained::retain(state.native_view.cast::<NSView>().as_ptr()) }
            .expect("presentation shutdown retains its native view");
        state.stop_display_link();
        (
            native_view,
            state.request_frame_callback.take(),
            state.deferred_frame.take(),
        )
    };
    let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
    panic_boundary.deliver(move || drop(request_frame_callback));
    panic_boundary.deliver(move || {
        deferred_frame::complete(deferred_frame, PlatformWindowPresentOutcome::Rejected)
    });
    // Retire arbitrary panic payloads before any later quiescence rejection can return.
    panic_boundary.isolate_at_native_boundary("a macOS presentation surface quiescence");

    // AppKit may synchronously call back during layer detachment. WGPU retains the layer
    // through GPU completion, while the retired view can use an ordinary backing layer.
    wgpu_surface::detach_layer(&native_view);

    let Some(mut state) = window_state.try_lock() else {
        return PlatformPresentationShutdownOutcome::Rejected;
    };
    if shutdown.snapshot().window_id() != state.handle.window_id() {
        return PlatformPresentationShutdownOutcome::Rejected;
    }
    if state.renderer.quiesce_surface(shutdown) == WgpuSurfaceShutdownProgress::Quiesced {
        PlatformPresentationShutdownOutcome::Quiesced
    } else {
        PlatformPresentationShutdownOutcome::Rejected
    }
}

fn finish_native_close(
    window_state: &Arc<Mutex<MacWindowState>>,
    this: &AnyObject,
    shutdown: &WindowPresentationShutdownTicket,
) -> bool {
    unsafe {
        let (retirement, close_callback) = {
            let Some(mut lock) = window_state.try_lock() else {
                return false;
            };
            if !lock.renderer.is_quiesced_for(shutdown) {
                return false;
            }
            if !shutdown.acknowledge_native_terminal() {
                let snapshot = shutdown.snapshot();
                log::error!(
                    "native macOS window could not acknowledge terminal after presentation quiescence for window {:?}, generation {}",
                    snapshot.window_id(),
                    snapshot.generation(),
                );
                return false;
            }
            (lock.mark_closed(), lock.close_callback.take())
        };

        let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
        retirement.retire(&mut panic_boundary);
        let _sheets = sheet::detach_related(window_state);
        detach_native_transient_relationships(this as *const AnyObject as *mut AnyObject);
        if let Some(callback) = close_callback {
            panic_boundary.deliver(callback);
        }

        let superclass = window_callback_superclass(this);
        let _: () = msg_send![super(this, superclass), close];
        panic_boundary.isolate_at_native_boundary("a macOS native window close");
    }
    true
}

extern "C" fn view_did_change_backing_properties(this: &AnyObject, _: Sel) {
    if let Some(window_state) = unsafe { try_get_window_state(this) } {
        update_window_scale_factor(&window_state);
    }
}

extern "C" fn set_frame_size(this: &AnyObject, _: Sel, size: NSSize) {
    fn convert(value: NSSize) -> Size<Pixels> {
        Size {
            width: px(value.width as f32),
            height: px(value.height as f32),
        }
    }

    let new_size = convert(size);
    let old_size = unsafe {
        let old_frame: NSRect = msg_send![this, frame];
        convert(old_frame.size)
    };

    if old_size == new_size {
        return;
    }

    unsafe {
        let _: () = msg_send![super(this, class!(NSView)), setFrameSize: size];
    }

    let Some(window_state) = (unsafe { try_get_window_state(this) }) else {
        return;
    };
    let mut lock = window_state.lock();
    let renderer_geometry = renderer_geometry_for_frame_size(lock.renderer_geometry, new_size);
    lock.update_renderer_geometry(renderer_geometry);
    let stale_frame = deferred_frame::take_stale(&mut lock);
    drop(lock);
    deferred_frame::complete(stale_frame, PlatformWindowPresentOutcome::RepaintRequired);
}

extern "C" fn display_layer(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let signal_at = PlatformFrameSignal::capture(Instant::now);
    let Some(window_state) = (unsafe { try_get_window_state(this) }) else {
        return;
    };
    let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
    let delivery = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        deliver_window_request_frame(
            &window_state,
            MacRequestFrameDeliveryMode::DisplayTransaction,
            RequestFrameOptions {
                signal_at,
                signal_source: FrameRequestSource::NativeCallback,
                ..Default::default()
            },
            &mut panic_boundary,
        );
    }));
    if let Err(panic) = delivery {
        panic_boundary.retain(panic);
    }
    panic_boundary.isolate_at_native_boundary("a macOS display-layer frame callback");
}

fn step(window_state: &Arc<Mutex<MacWindowState>>) {
    let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
    let delivery = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (signal_at, signal_source) = {
            let state = window_state.lock();
            let FrameSource::DisplayLink(Some(source)) = &state.frame_source else {
                return;
            };
            if !source.is_running() {
                return;
            }
            source.take_signal().map_or(
                (None, FrameRequestSource::NativeCallback),
                |(at, source)| (Some(at), source),
            )
        };
        deliver_window_request_frame(
            window_state,
            MacRequestFrameDeliveryMode::DisplayLinkTick,
            RequestFrameOptions {
                signal_at,
                signal_source,
                ..Default::default()
            },
            &mut panic_boundary,
        );
    }));
    if let Err(panic) = delivery {
        panic_boundary.retain(panic);
    }
    panic_boundary.isolate_at_native_boundary("a macOS display-link frame callback");
}

fn appkit_frame(window_state: &Arc<Mutex<MacWindowState>>, generation: FrameLinkGeneration) {
    let signal_at = PlatformFrameSignal::capture(Instant::now);
    let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
    let delivery = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (frames, options) = {
            let state = window_state.lock();
            if state.is_closed() {
                return;
            }
            let FrameSource::AppKit(frames) = &state.frame_source else {
                return;
            };
            let frames = frames.clone();
            let Some(options) = frames.begin_frame(generation, signal_at) else {
                return;
            };
            (frames, options)
        };
        let frame_delivery = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            deliver_window_request_frame(
                window_state,
                MacRequestFrameDeliveryMode::DisplayLinkTick,
                options,
                &mut panic_boundary,
            );
        }));
        if let Err(panic) = frame_delivery {
            panic_boundary.retain(panic);
        }
        let retry_pending = {
            let state = window_state.lock();
            let size = state.renderer.viewport_size();
            state.deferred_frame.is_some()
                && size.width.0 > 0
                && size.height.0 > 0
                && state
                    .native_window()
                    .occlusionState()
                    .contains(NSWindowOcclusionState::Visible)
        };
        frames.end_frame(generation, retry_pending);
    }));
    if let Err(panic) = delivery {
        panic_boundary.retain(panic);
    }
    panic_boundary.isolate_at_native_boundary("an AppKit display-link frame callback");
}

extern "C" fn valid_attributes_for_marked_text(_: &AnyObject, _: Sel) -> *mut AnyObject {
    unsafe { msg_send![class!(NSArray), array] }
}

extern "C" fn has_marked_text(this: &AnyObject, _: Sel) -> Bool {
    let has_marked_text_result =
        with_input_handler(this, |input_handler| input_handler.marked_text_range()).flatten();

    has_marked_text_result.is_some().to_objc()
}

extern "C" fn marked_range(this: &AnyObject, _: Sel) -> NSRange {
    let marked_range_result =
        with_input_handler(this, |input_handler| input_handler.marked_text_range()).flatten();

    marked_range_result.map_or(NSRange::invalid(), |range| range.into())
}

extern "C" fn selected_range(this: &AnyObject, _: Sel) -> NSRange {
    let selected_range_result = with_input_handler(this, |input_handler| {
        input_handler.selected_text_range(false)
    })
    .flatten();

    selected_range_result.map_or(NSRange::invalid(), |selection| selection.range.into())
}

extern "C" fn first_rect_for_character_range(
    this: &AnyObject,
    _: Sel,
    range: NSRange,
    _: *mut NSRange,
) -> NSRect {
    let frame = get_frame(this);
    let Some(range) = range.to_range() else {
        return NSRect::new(NSPoint::new(0., 0.), NSSize::new(0., 0.));
    };
    with_input_handler(this, |input_handler| input_handler.bounds_for_range(range))
        .flatten()
        .map_or(
            NSRect::new(NSPoint::new(0., 0.), NSSize::new(0., 0.)),
            |bounds| {
                NSRect::new(
                    NSPoint::new(
                        frame.origin.x + bounds.origin.x.as_f32() as f64,
                        frame.origin.y + frame.size.height
                            - bounds.origin.y.as_f32() as f64
                            - bounds.size.height.as_f32() as f64,
                    ),
                    NSSize::new(
                        bounds.size.width.as_f32() as f64,
                        bounds.size.height.as_f32() as f64,
                    ),
                )
            },
        )
}

fn get_frame(this: &AnyObject) -> NSRect {
    unsafe {
        let state = get_window_state(this);
        let lock = state.lock();
        let mut frame = lock.native_window().frame();
        let content_layout_rect: NSRect = msg_send![lock.native_window, contentLayoutRect];
        let style_mask: NSWindowStyleMask = msg_send![lock.native_window, styleMask];
        if !style_mask.contains(NSWindowStyleMask::FullSizeContentView) {
            frame.origin.y -= frame.size.height - content_layout_rect.size.height;
        }
        frame
    }
}

extern "C" fn insert_text(
    this: &AnyObject,
    _: Sel,
    text: *mut AnyObject,
    replacement_range: NSRange,
) {
    unsafe {
        let is_attributed_string: Bool = msg_send![text, isKindOfClass: class!(NSAttributedString)];
        let text: *mut AnyObject = if is_attributed_string == Bool::YES {
            msg_send![text, string]
        } else {
            text
        };

        let text = text.to_str();
        let replacement_range = replacement_range.to_range();
        let _ = with_input_handler(this, |input_handler| {
            input_handler.replace_text_in_range(replacement_range, text)
        });
    }
}

extern "C" fn set_marked_text(
    this: &AnyObject,
    _: Sel,
    text: *mut AnyObject,
    selected_range: NSRange,
    replacement_range: NSRange,
) {
    unsafe {
        let is_attributed_string: Bool = msg_send![text, isKindOfClass: class!(NSAttributedString)];
        let text: *mut AnyObject = if is_attributed_string == Bool::YES {
            msg_send![text, string]
        } else {
            text
        };
        let selected_range = selected_range.to_range();
        let replacement_range = replacement_range.to_range();
        let text = text.to_str();
        let _ = with_input_handler(this, |input_handler| {
            input_handler.replace_and_mark_text_in_range(replacement_range, text, selected_range)
        });
    }
}
extern "C" fn unmark_text(this: &AnyObject, _: Sel) {
    let _ = with_input_handler(this, |input_handler| input_handler.unmark_text());
}

extern "C" fn attributed_substring_for_proposed_range(
    this: &AnyObject,
    _: Sel,
    range: NSRange,
    actual_range: *mut NSRange,
) -> *mut AnyObject {
    with_input_handler(this, |input_handler| {
        let range = range.to_range()?;
        if range.is_empty() {
            return None;
        }
        let mut adjusted: Option<Range<usize>> = None;

        let selected_text = input_handler.text_for_range(range.clone(), &mut adjusted)?;
        if !actual_range.is_null()
            && let Some(adjusted) = adjusted
            && adjusted != range
        {
            unsafe { actual_range.write(NSRange::from(adjusted)) };
        }
        unsafe {
            let string: *mut AnyObject = msg_send![class!(NSAttributedString), alloc];
            let string: *mut AnyObject =
                msg_send![string, initWithString: ns_string(&selected_text)];
            Some(string)
        }
    })
    .flatten()
    .unwrap_or(ptr::null_mut::<AnyObject>())
}

// We ignore which selector it asks us to do because the user may have
// bound the shortcut to something else.
extern "C" fn do_command_by_selector(this: &AnyObject, _: Sel, _: Sel) {
    let state = unsafe { get_window_state(this) };
    let mut lock = state.as_ref().lock();
    if lock.is_closed() || lock.interaction_is_quiesced() {
        return;
    }
    let _physical_frame_mask =
        MacNativePointerPhysicalFrameScope::enter(&lock.native_pointer_frame, None);
    let keystroke = lock.keystroke_for_do_command.take();
    let event_callback = lock.event_callback.clone();
    drop(lock);

    if let Some(handled) = keystroke.map(|keystroke| {
        event_callback.dispatch(PlatformInput::KeyDown(KeyDownEvent {
            keystroke,
            is_held: false,
            prefer_character_input: false,
        }))
    }) {
        state.as_ref().lock().do_command_handled = Some(!handled.propagate);
    }
}

extern "C" fn view_did_change_effective_appearance(this: &AnyObject, _: Sel) {
    unsafe {
        let state = get_window_state(this);
        let callback = {
            let lock = state.as_ref().lock();
            if lock.is_closed() {
                return;
            }
            lock.appearance_changed_callback.clone()
        };
        if let Some(callback) = callback {
            callback();
        }
        let mut lock = state.lock();
        if !lock.is_closed() {
            lock.move_traffic_light();
        }
    }
}

extern "C" fn accepts_first_mouse(this: &AnyObject, _: Sel, _: *mut AnyObject) -> Bool {
    let window_state = unsafe { get_window_state(this) };
    let mut lock = window_state.as_ref().lock();
    if lock.interaction_is_quiesced() {
        lock.first_mouse = false;
        return Bool::NO;
    }
    lock.first_mouse = macos_click_can_activate(lock.activation_policy);
    Bool::YES
}

extern "C" fn opaque_rect_for_window_move_when_in_titlebar(this: &AnyObject, _: Sel) -> NSRect {
    let window_state = unsafe { get_window_state(this) };
    let app_owns_titlebar_drag = window_state.lock().app_owns_titlebar_drag;
    if app_owns_titlebar_drag {
        unsafe { msg_send![this, bounds] }
    } else {
        NSRect::ZERO
    }
}

extern "C" fn character_index_for_point(this: &AnyObject, _: Sel, position: NSPoint) -> NSUInteger {
    let position = screen_point_to_gpui_point(this, position);
    with_input_handler(this, |input_handler| {
        input_handler.character_index_for_point(position)
    })
    .flatten()
    .unwrap_or(NSNotFound as NSUInteger)
}

fn screen_point_to_gpui_point(this: &AnyObject, position: NSPoint) -> Point<Pixels> {
    let frame = get_frame(this);
    let window_x = position.x - frame.origin.x;
    let window_y = frame.size.height - (position.y - frame.origin.y);

    point(px(window_x as f32), px(window_y as f32))
}

extern "C" fn dragging_entered(
    this: &AnyObject,
    _: Sel,
    dragging_info: *mut AnyObject,
) -> NSDragOperation {
    let is_source_window = file_drag::is_drag_from_this_window(this, dragging_info);
    let window_state = unsafe { get_window_state(this) };
    let position = drag_event_position(&window_state, dragging_info);
    let paths = external_paths_from_event(dragging_info);
    if let Some(event) = paths.map(|paths| FileDropEvent::Entered { position, paths })
        && file_drag::send_file_drop_event(window_state, dragging_info, event)
    {
        return if is_source_window {
            NSDragOperation::Move
        } else {
            NSDragOperation::Copy
        };
    }
    NSDragOperation::None
}

extern "C" fn dragging_updated(
    this: &AnyObject,
    _: Sel,
    dragging_info: *mut AnyObject,
) -> NSDragOperation {
    let is_source_window = file_drag::is_drag_from_this_window(this, dragging_info);
    let window_state = unsafe { get_window_state(this) };
    let position = drag_event_position(&window_state, dragging_info);
    if file_drag::send_file_drop_event(
        window_state,
        dragging_info,
        FileDropEvent::Pending { position },
    ) {
        if is_source_window {
            NSDragOperation::Move
        } else {
            NSDragOperation::Copy
        }
    } else {
        NSDragOperation::None
    }
}

extern "C" fn dragging_exited(this: &AnyObject, _: Sel, dragging_info: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    file_drag::send_file_drop_event(window_state, dragging_info, FileDropEvent::Exited);
}

extern "C" fn perform_drag_operation(
    this: &AnyObject,
    _: Sel,
    dragging_info: *mut AnyObject,
) -> Bool {
    let window_state = unsafe { get_window_state(this) };
    let position = drag_event_position(&window_state, dragging_info);
    file_drag::send_file_drop_event(
        window_state,
        dragging_info,
        FileDropEvent::Submit { position },
    )
    .to_objc()
}

fn external_paths_from_event(dragging_info: *mut AnyObject) -> Option<ExternalPaths> {
    let mut paths = SmallVec::new();
    let pasteboard: *mut AnyObject = unsafe { msg_send![dragging_info, draggingPasteboard] };
    if pasteboard.is_null() {
        return None;
    }
    #[expect(
        deprecated,
        reason = "File-drop decoding expects a property-list array of paths; replacing NSFilenamesPboardType requires migrating both registration and decoding to file URLs"
    )]
    let filenames: *mut NSArray<NSString> =
        unsafe { msg_send![pasteboard, propertyListForType: NSFilenamesPboardType] };
    let filenames = unsafe { filenames.as_ref() }?;
    for file in filenames {
        let path = unsafe {
            let f = file.UTF8String();
            CStr::from_ptr(f).to_string_lossy().into_owned()
        };
        paths.push(PathBuf::from(path))
    }
    Some(ExternalPaths(paths))
}

extern "C" fn conclude_drag_operation(this: &AnyObject, _: Sel, dragging_info: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    file_drag::send_file_drop_event(window_state, dragging_info, FileDropEvent::Exited);
}

async fn synthetic_drag(
    window_state: Weak<Mutex<MacWindowState>>,
    drag_id: usize,
    event: MouseMoveEvent,
    physical_pressed_button: Option<MouseButton>,
    executor: BackgroundExecutor,
) {
    loop {
        executor.timer(Duration::from_millis(16)).await;
        if let Some(window_state) = window_state.upgrade() {
            let (event_callback, _physical_frame_mask) = {
                let mut lock = window_state.lock();
                if lock.is_closed()
                    || lock.interaction_is_quiesced()
                    || lock.synthetic_drag_counter != drag_id
                    || lock.external_drag.is_some()
                    || lock.file_drop_sequence.is_some()
                {
                    break;
                }
                let pressed: NSUInteger =
                    unsafe { msg_send![class!(NSEvent), pressedMouseButtons] };
                if !file_drag::synthetic_drag_button_is_pressed(physical_pressed_button, pressed) {
                    lock.synthetic_drag_counter += 1;
                    break;
                }
                (
                    lock.event_callback.clone(),
                    MacNativePointerPhysicalFrameScope::enter(&lock.native_pointer_frame, None),
                )
            };
            event_callback.dispatch(PlatformInput::MouseMove(event.clone()));
        } else {
            break;
        }
    }
}

fn drag_event_position(
    window_state: &Mutex<MacWindowState>,
    dragging_info: *mut AnyObject,
) -> Point<Pixels> {
    let drag_location: NSPoint = unsafe { msg_send![dragging_info, draggingLocation] };
    convert_mouse_position(drag_location, window_state.lock().content_size().height)
}

fn with_input_handler<F, R>(window: &AnyObject, f: F) -> Option<R>
where
    F: FnOnce(&mut PlatformInputHandler) -> R,
{
    let window_state = unsafe { get_window_state(window) };
    let (input_handler_slot, interaction_quiesced) = {
        let lock = window_state.as_ref().lock();
        if lock.is_closed() || lock.interaction_is_quiesced() {
            return None;
        }
        (
            lock.input_handler.clone(),
            lock.interaction_quiesced.clone(),
        )
    };
    input_handler_slot
        .with_handler(|handler| (!interaction_quiesced.load(Ordering::Acquire)).then(|| f(handler)))
        .flatten()
}

fn display_id_for_screen(screen: &NSScreen) -> Option<CGDirectDisplayID> {
    unsafe {
        let device_description: *mut AnyObject = msg_send![screen, deviceDescription];
        if device_description.is_null() {
            return None;
        }
        let screen_number_key: *mut AnyObject = ns_string("NSScreenNumber");
        let screen_number: *mut AnyObject =
            msg_send![device_description, objectForKey: screen_number_key];
        if screen_number.is_null() {
            return None;
        }
        let screen_number: NSUInteger = msg_send![screen_number, unsignedIntegerValue];
        CGDirectDisplayID::try_from(screen_number)
            .ok()
            .filter(|id| *id != 0)
    }
}

extern "C" fn blurred_view_init_with_frame(
    this: &AnyObject,
    _: Sel,
    frame: NSRect,
) -> *mut AnyObject {
    unsafe {
        let view: *mut AnyObject =
            msg_send![super(this, class!(NSVisualEffectView)), initWithFrame: frame];
        if let Some(effect) = view.cast::<NSVisualEffectView>().as_ref() {
            effect.setMaterial(NSVisualEffectMaterial::UnderWindowBackground);
            effect.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            effect.setState(NSVisualEffectState::Active);
        }
        view
    }
}

extern "C" fn blurred_view_update_layer(this: &AnyObject, _: Sel) {
    unsafe {
        let _: () = msg_send![super(this, class!(NSVisualEffectView)), updateLayer];
        let layer: *mut AnyObject = msg_send![this, layer];
        if !layer.is_null() {
            remove_layer_background(layer);
        }
    }
}

unsafe fn remove_layer_background(layer: *mut AnyObject) {
    unsafe {
        let _: () = msg_send![layer, setBackgroundColor: None::<&CGColor>];

        let class_name: *mut AnyObject = msg_send![layer, className];
        if msg_send![class_name, isEqualToString: ns_string("CAChameleonLayer")] {
            let _: () = msg_send![layer, setHidden: Bool::YES];
            return;
        }

        let filters: *mut AnyObject = msg_send![layer, filters];
        if !filters.is_null() {
            let test_string: *mut AnyObject = ns_string("Saturat");
            let count: NSUInteger = msg_send![filters, count];
            for i in 0..count {
                let filter: *mut AnyObject = msg_send![filters, objectAtIndex: i];
                let description: *mut AnyObject = msg_send![filter, description];
                let hit: Bool = msg_send![description, containsString: test_string];
                if hit == Bool::NO {
                    continue;
                }

                let all_indices = NSRange {
                    location: 0,
                    length: count,
                };
                let indices: *mut AnyObject = msg_send![class!(NSMutableIndexSet), indexSet];
                let _: () = msg_send![indices, addIndexesInRange: all_indices];
                let _: () = msg_send![indices, removeIndex:i];
                let filtered: *mut AnyObject = msg_send![filters, objectsAtIndexes: indices];
                let _: () = msg_send![layer, setFilters: filtered];
                break;
            }
        }

        let sublayers: *mut AnyObject = msg_send![layer, sublayers];
        if !sublayers.is_null() {
            let count: NSUInteger = msg_send![sublayers, count];
            for i in 0..count {
                let sublayer: *mut AnyObject = msg_send![sublayers, objectAtIndex: i];
                remove_layer_background(sublayer);
            }
        }
    }
}

extern "C" fn add_titlebar_accessory_view_controller(
    this: &AnyObject,
    _: Sel,
    view_controller: *mut AnyObject,
) {
    unsafe {
        let superclass = window_callback_superclass(this);
        let _: () =
            msg_send![super(this, superclass), addTitlebarAccessoryViewController: view_controller];

        // Hide the native tab bar and set its height to 0, since we render our own.
        let accessory_view: *mut AnyObject = msg_send![view_controller, view];
        let _: () = msg_send![accessory_view, setHidden: Bool::YES];
        let mut frame: NSRect = msg_send![accessory_view, frame];
        frame.size.height = 0.0;
        let _: () = msg_send![accessory_view, setFrame: frame];
    }
}

extern "C" fn move_tab_to_new_window(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    unsafe {
        let window_state = get_window_state(this);
        if !window_state.lock().admits_native_tabbing() {
            return;
        }
        let superclass = window_callback_superclass(this);
        let _: () =
            msg_send![super(this, superclass), moveTabToNewWindow:ptr::null_mut::<AnyObject>()];

        let callback = {
            let lock = window_state.as_ref().lock();
            if !lock.admits_native_tabbing() {
                return;
            }
            lock.move_tab_to_new_window_callback.clone()
        };
        if let Some(callback) = callback {
            callback();
        }
    }
}

extern "C" fn merge_all_windows(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    unsafe {
        let window_state = get_window_state(this);
        if !window_state.lock().admits_native_tabbing() {
            return;
        }
        let superclass = window_callback_superclass(this);
        let _: () =
            msg_send![super(this, superclass), mergeAllWindows:ptr::null_mut::<AnyObject>()];

        let callback = {
            let lock = window_state.as_ref().lock();
            if !lock.admits_native_tabbing() {
                return;
            }
            lock.merge_all_windows_callback.clone()
        };
        if let Some(callback) = callback {
            callback();
        }
    }
}

extern "C" fn select_next_tab(this: &AnyObject, _sel: Sel, _id: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    let callback = {
        let lock = window_state.as_ref().lock();
        if !lock.admits_native_tabbing() {
            return;
        }
        lock.select_next_tab_callback.clone()
    };
    if let Some(callback) = callback {
        callback();
    }
}

extern "C" fn select_previous_tab(this: &AnyObject, _sel: Sel, _id: *mut AnyObject) {
    let window_state = unsafe { get_window_state(this) };
    let callback = {
        let lock = window_state.as_ref().lock();
        if !lock.admits_native_tabbing() {
            return;
        }
        lock.select_previous_tab_callback.clone()
    };
    if let Some(callback) = callback {
        callback();
    }
}

extern "C" fn toggle_tab_bar(this: &AnyObject, _sel: Sel, _id: *mut AnyObject) {
    unsafe {
        let window_state = get_window_state(this);
        if !window_state.lock().admits_native_tabbing() {
            return;
        }
        let superclass = window_callback_superclass(this);
        let _: () = msg_send![super(this, superclass), toggleTabBar:ptr::null_mut::<AnyObject>()];

        let callback = {
            let mut lock = window_state.as_ref().lock();
            if !lock.admits_native_tabbing() {
                return;
            }
            lock.move_traffic_light();
            lock.toggle_tab_bar_callback.clone()
        };
        if let Some(callback) = callback {
            callback();
        }
    }
}

#[cfg(test)]
mod creation_projection_tests {
    use super::*;

    fn restore_bounds() -> Bounds<Pixels> {
        Bounds::new(point(px(120.0), px(80.0)), size(px(1024.0), px(768.0)))
    }

    #[test]
    fn native_state_restore_command_rejects_an_expired_window() {
        let window_state = Weak::new();
        let state = Arc::from([1_u8, 2, 3]);
        assert_eq!(
            dispatch_mac_window_command(
                &window_state,
                PlatformWindowCommand::RestoreNativeWindowState(state),
            ),
            PlatformWindowCommandOutcome::WindowClosed,
        );
    }

    #[test]
    fn nested_display_transaction_frames_only_restore_after_the_outermost_frame() {
        let mut depth = MacDisplayTransactionFrameDepth::default();

        assert!(depth.enter());
        assert!(!depth.enter());
        assert!(!depth.leave());
        assert!(depth.leave());
    }

    fn assert_client_geometry_round_trip(
        screen_frame: NSRect,
        display_bounds: Bounds<Pixels>,
        client_bounds: Bounds<Pixels>,
    ) {
        let content_rect = global_client_bounds_to_appkit_content_rect(
            client_bounds,
            screen_frame,
            display_bounds,
        );
        assert_eq!(
            appkit_content_rect_to_global_client_bounds(content_rect, screen_frame, display_bounds,),
            client_bounds
        );
    }

    #[test]
    fn client_geometry_round_trips_across_signed_desktop_coordinates() {
        assert_client_geometry_round_trip(
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1920.0, 1080.0)),
            Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0))),
            restore_bounds(),
        );
        assert_client_geometry_round_trip(
            NSRect::new(NSPoint::new(-1440.0, 0.0), NSSize::new(1440.0, 900.0)),
            Bounds::new(point(px(-1440.0), px(0.0)), size(px(1440.0), px(900.0))),
            Bounds::new(point(px(-1300.0), px(140.0)), size(px(900.0), px(600.0))),
        );
        assert_client_geometry_round_trip(
            NSRect::new(NSPoint::new(0.0, 1080.0), NSSize::new(1440.0, 900.0)),
            Bounds::new(point(px(0.0), px(-900.0)), size(px(1440.0), px(900.0))),
            Bounds::new(point(px(160.0), px(-780.0)), size(px(800.0), px(500.0))),
        );
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct TestNativeObservation {
        topology_generation: u64,
        bounds: Bounds<Pixels>,
        scale_factor: f32,
        display_id: u64,
        is_fullscreen: bool,
        is_active: bool,
    }

    fn native_observation(
        bounds: Bounds<Pixels>,
        topology_generation: u64,
    ) -> TestNativeObservation {
        TestNativeObservation {
            topology_generation,
            bounds,
            scale_factor: 2.0,
            display_id: 7,
            is_fullscreen: false,
            is_active: true,
        }
    }

    pub(super) fn complete_native_observation() -> MacWindowNativeObservation {
        let client_rect = global_client_bounds_to_appkit_content_rect(
            restore_bounds(),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1920.0, 1080.0)),
            Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0))),
        );
        MacWindowNativeObservation {
            topology_generation: 1,
            bounds: restore_bounds(),
            native_outer_rect: client_rect,
            native_client_rect: client_rect,
            physical_geometry: None,
            display: crate::macos::display::tests::display(7_u128 << 64, 0.0, 0.0, 2.0, 1_920.0),
            accepts_pointer_input: true,
            is_minimized: false,
            is_maximized: false,
            is_fullscreen: false,
            simple_fullscreen_restore_bounds: None,
            is_active: false,
            style_mask: NSWindowStyleMask::Titled.bits(),
            titlebar_appears_transparent: true,
        }
    }

    #[test]
    fn backing_observation_during_view_attachment_establishes_the_initial_baseline() {
        let observation = complete_native_observation();
        let changes = MacWindowNativeObservationChanges::between(None, observation);

        assert_eq!(changes, MacWindowNativeObservationChanges::default());
    }

    #[test]
    fn observations_after_view_attachment_preserve_real_geometry_and_state_changes() {
        let initial = complete_native_observation();
        let later = MacWindowNativeObservation {
            topology_generation: 2,
            bounds: Bounds::new(point(px(-800.0), px(120.0)), size(px(900.0), px(640.0))),
            display: crate::macos::display::tests::display(
                9_u128 << 64,
                -1_920.0,
                0.0,
                1.0,
                1_920.0,
            ),
            is_maximized: true,
            ..initial
        };

        assert_eq!(
            MacWindowNativeObservationChanges::between(Some(initial), later),
            MacWindowNativeObservationChanges {
                renderer_geometry_changed: true,
                moved: true,
                display_changed: true,
                minimized_or_maximized_changed: true,
                state_changed: true,
            },
        );
        assert_eq!(
            MacWindowNativeObservationChanges::between(Some(later), later),
            MacWindowNativeObservationChanges::default(),
        );
    }

    #[test]
    fn unstable_native_sample_retains_the_previous_whole_fact() {
        let previous = native_observation(restore_bounds(), 1);
        let mut committed = Some(previous);
        let next_bounds = Bounds::new(point(px(-800.0), px(120.0)), size(px(900.0), px(640.0)));
        let first = native_observation(next_bounds, 2);
        let second = TestNativeObservation {
            is_fullscreen: true,
            ..first
        };

        assert!(!commit_stable_native_observation(
            &mut committed,
            Some(first),
            Some(second),
        ));
        assert_eq!(committed, Some(previous));
    }

    #[test]
    fn stable_native_sample_commits_geometry_display_scale_and_state_together() {
        let previous = native_observation(restore_bounds(), 1);
        let next = TestNativeObservation {
            topology_generation: 2,
            bounds: Bounds::new(point(px(-800.0), px(120.0)), size(px(900.0), px(640.0))),
            scale_factor: 1.0,
            display_id: 9,
            is_active: false,
            ..previous
        };
        let mut committed = Some(previous);

        assert!(commit_stable_native_observation(
            &mut committed,
            Some(next),
            Some(next),
        ));
        assert_eq!(committed, Some(next));
    }

    #[test]
    fn display_fact_only_changes_wake_window_consumers() {
        let origin = point(px(40.0), px(60.0));
        let moved_origin = point(px(41.0), px(60.0));

        assert!(!moved_or_display_facts_changed(
            origin, &7_u64, origin, &7_u64
        ));
        assert!(moved_or_display_facts_changed(
            origin,
            &7_u64,
            moved_origin,
            &7_u64
        ));
        assert!(moved_or_display_facts_changed(
            origin, &7_u64, origin, &8_u64
        ));
    }

    #[test]
    fn observation_effect_drain_keeps_reentrant_batches_fifo() {
        let mut drain = MacWindowSerialEffectDrain::default();

        assert!(drain.enqueue("became-key"));
        assert!(!drain.enqueue("state-changed"));
        assert!(!drain.enqueue("fullscreen-entered"));
        assert_eq!(drain.pop_next(), Some("became-key"));
        assert_eq!(drain.pop_next(), Some("state-changed"));

        // This models a state callback committing a new batch while the outer drain still owns an
        // older fullscreen effect. The reentrant edge must append after every older batch.
        assert!(!drain.enqueue("resigned-key"));
        assert_eq!(drain.pop_next(), Some("fullscreen-entered"));
        assert_eq!(drain.pop_next(), Some("resigned-key"));

        // Ownership also remains with the active drain while the last popped callback runs.
        assert!(!drain.enqueue("reentrant-after-last-pop"));
        assert_eq!(drain.pop_next(), Some("reentrant-after-last-pop"));
        assert_eq!(drain.pop_next(), None);

        assert!(drain.enqueue("next-independent-drain"));
        assert_eq!(drain.pop_next(), Some("next-independent-drain"));
        assert_eq!(drain.pop_next(), None);

        assert!(drain.enqueue("cancelled"));
        drain.cancel();
        assert_eq!(drain.pop_next(), None);
        assert!(drain.enqueue("after-cancel"));
        assert_eq!(drain.pop_next(), Some("after-cancel"));
        assert_eq!(drain.pop_next(), None);
    }

    #[test]
    fn active_effect_completion_precedes_reentrant_moved_and_fullscreen_batches() {
        let mut drain = MacWindowSerialEffectDrain::default();
        let mut delivered = Vec::new();
        assert!(drain.enqueue("active"));

        while let Some(effect) = drain.pop_next() {
            if effect == "active" {
                delivered.push("active-start");
                assert!(!drain.enqueue("moved"));
                assert!(!drain.enqueue("fullscreen"));
                delivered.push("active-end");
            } else {
                delivered.push(effect);
            }
        }

        assert_eq!(
            delivered,
            vec!["active-start", "active-end", "moved", "fullscreen"]
        );
    }

    #[test]
    fn observation_effect_drain_continues_after_callback_panic_without_replay() {
        let mut drain = MacWindowSerialEffectDrain::default();
        assert!(drain.enqueue("already-applied"));
        assert!(!drain.enqueue("older-pending"));

        let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
        let mut delivered = Vec::new();
        while let Some(effect) = drain.pop_next() {
            delivered.push(effect);
            panic_boundary.deliver(|| {
                if effect == "already-applied" {
                    assert!(!drain.enqueue("callback-reentrant"));
                    panic!("effect callback panic");
                }
            });
            if effect == "already-applied" {
                assert!(!drain.enqueue("after-panic"));
            }
        }

        assert_eq!(
            delivered,
            vec![
                "already-applied",
                "older-pending",
                "callback-reentrant",
                "after-panic",
            ]
        );
        let panic = panic_boundary.into_first_panic().unwrap();
        assert_eq!(
            panic.downcast_ref::<&'static str>(),
            Some(&"effect callback panic")
        );
        mem::forget(panic);

        assert!(drain.enqueue("next-independent-drain"));
        assert_eq!(drain.pop_next(), Some("next-independent-drain"));
        assert_eq!(drain.pop_next(), None);
    }

    #[test]
    fn callback_panic_boundary_continues_remaining_same_batch_effects_exactly_once() {
        let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
        let mut delivered = Vec::new();

        panic_boundary.deliver(|| {
            delivered.push("resize");
            panic!("resize callback panic");
        });
        panic_boundary.deliver(|| delivered.push("moved"));
        panic_boundary.deliver(|| delivered.push("state"));

        assert_eq!(delivered, vec!["resize", "moved", "state"]);
        let panic = panic_boundary.into_first_panic().unwrap();
        assert_eq!(
            panic.downcast_ref::<&'static str>(),
            Some(&"resize callback panic")
        );
        mem::forget(panic);
    }

    #[test]
    fn callback_panic_boundary_never_drops_arbitrary_payloads() {
        struct PanicPayload(Arc<AtomicU64>);

        impl Drop for PanicPayload {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
                panic!("panic payload destructor must remain isolated");
            }
        }

        let drops = Arc::new(AtomicU64::new(0));
        let mut panic_boundary = MacWindowCallbackPanicBoundary::default();
        for _ in 0..2 {
            let drops = Arc::clone(&drops);
            panic_boundary.deliver(|| std::panic::panic_any(PanicPayload(drops)));
        }

        panic_boundary.isolate_at_native_boundary("a test callback");
        assert_eq!(drops.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn should_close_panic_denies_close_and_restores_callback_checkout() {
        let callback = PlatformShouldCloseCallbackSlot::default();
        let calls = Rc::new(Cell::new(0));
        callback.set(Box::new({
            let calls = calls.clone();
            move || {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    panic!("injected close-query panic");
                }
                true
            }
        }));

        assert!(!invoke_should_close_callback(&callback));
        assert!(invoke_should_close_callback(&callback));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn should_close_checkout_drop_panic_denies_close_and_preserves_replacement() {
        struct PanicOnDrop(Rc<Cell<usize>>);

        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
                panic!("injected close-query checkout destructor panic");
            }
        }

        let callback = PlatformShouldCloseCallbackSlot::default();
        let drops = Rc::new(Cell::new(0));
        let replacement_calls = Rc::new(Cell::new(0));
        callback.set(Box::new({
            let callback = callback.clone();
            let guard = PanicOnDrop(drops.clone());
            let replacement_calls = replacement_calls.clone();
            move || {
                let _guard = &guard;
                callback.set(Box::new({
                    let calls = replacement_calls.clone();
                    move || {
                        calls.set(calls.get() + 1);
                        true
                    }
                }));
                true
            }
        }));

        assert!(!invoke_should_close_callback(&callback));
        assert_eq!(drops.get(), 1);
        assert!(invoke_should_close_callback(&callback));
        assert_eq!(replacement_calls.get(), 1);
    }

    #[test]
    fn should_close_panic_never_drops_an_arbitrary_payload() {
        struct PanicPayload(Arc<AtomicU64>);

        impl Drop for PanicPayload {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
                panic!("close-query panic payload must not be dropped");
            }
        }

        let callback = PlatformShouldCloseCallbackSlot::default();
        let drops = Arc::new(AtomicU64::new(0));
        callback.set(Box::new({
            let drops = drops.clone();
            move || std::panic::panic_any(PanicPayload(drops.clone()))
        }));

        assert!(!invoke_should_close_callback(&callback));
        assert_eq!(drops.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn queued_activation_effects_preserve_each_native_signal_time() {
        let first_at = Instant::now();
        let second_at = first_at + Duration::from_millis(25);
        let mut first = MacWindowPendingObservationEvent::observed(
            MacWindowObservationEvent::Active(MacWindowActiveEvent::BecameKey),
            1_u8,
        );
        first.signal_at = Some(first_at);
        let mut second = MacWindowPendingObservationEvent::unobserved(
            MacWindowObservationEvent::Active(MacWindowActiveEvent::ResignedKey),
        );
        second.signal_at = Some(second_at);
        let mut events = MacWindowPendingObservationEvents::default();
        events.record(first);
        events.record(second);

        let batches = events.into_effect_batches(2);
        assert_eq!(batches.len(), 2);
        let first = batches[0].event.unwrap();
        let second = batches[1].event.unwrap();
        assert_eq!(first.signal_at, Some(first_at));
        assert_eq!(second.signal_at, Some(second_at));
        assert!(!first.is_latest_active);
        assert!(second.is_latest_active);
    }

    #[test]
    fn observation_effect_batches_preserve_cross_domain_native_order() {
        let mut events: MacWindowPendingObservationEvents<u8> =
            MacWindowPendingObservationEvents::default();
        events.record(MacWindowPendingObservationEvent::observed(
            MacWindowObservationEvent::Active(MacWindowActiveEvent::BecameKey),
            1,
        ));
        events.record(MacWindowPendingObservationEvent::observed(
            MacWindowObservationEvent::Moved,
            2,
        ));
        events.record(MacWindowPendingObservationEvent::observed(
            MacWindowObservationEvent::Fullscreen(MacFullscreenTransitionTerminal::Entered),
            3,
        ));

        let batches = events.into_effect_batches(4);
        assert_eq!(
            batches
                .iter()
                .map(|batch| batch.observation)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            batches
                .iter()
                .map(|batch| batch.event.map(|event| event.kind))
                .collect::<Vec<_>>(),
            vec![
                Some(MacWindowObservationEvent::Active(
                    MacWindowActiveEvent::BecameKey,
                )),
                Some(MacWindowObservationEvent::Moved),
                Some(MacWindowObservationEvent::Fullscreen(
                    MacFullscreenTransitionTerminal::Entered,
                )),
                None,
            ]
        );
    }

    #[test]
    fn paused_state_edges_preserve_maximize_restore_and_minimize_restore_order() {
        let zoomed = MacWindowStateExpectation::new(false, true);
        assert_eq!(
            MacWindowStateEventSource::Miniaturized.expected_state(zoomed),
            MacWindowStateExpectation::new(true, true)
        );
        assert_eq!(
            MacWindowStateEventSource::Deminiaturized
                .expected_state(MacWindowStateExpectation::new(true, true)),
            zoomed
        );

        let mut events: MacWindowPendingObservationEvents<u8> =
            MacWindowPendingObservationEvents::default();
        let cases = [
            MacWindowStateEvent::new(
                MacWindowStateEventSource::Resized,
                MacWindowStateExpectation::new(false, true),
            ),
            MacWindowStateEvent::new(
                MacWindowStateEventSource::Resized,
                MacWindowStateExpectation::new(false, false),
            ),
            MacWindowStateEvent::new(
                MacWindowStateEventSource::Miniaturized,
                MacWindowStateExpectation::new(true, false),
            ),
            MacWindowStateEvent::new(
                MacWindowStateEventSource::Deminiaturized,
                MacWindowStateExpectation::new(false, false),
            ),
        ];

        for (observation, event) in (1_u8..).zip(cases) {
            events.record(MacWindowPendingObservationEvent::observed(
                MacWindowObservationEvent::State(event),
                observation,
            ));
        }

        assert_eq!(
            events
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            cases.map(MacWindowObservationEvent::State)
        );
        assert_eq!(
            events
                .events
                .iter()
                .map(|event| event.observation)
                .collect::<Vec<_>>(),
            vec![Some(1), Some(2), Some(3), Some(4)]
        );
        assert_eq!(
            events
                .into_effect_batches(5)
                .into_iter()
                .map(|batch| batch.observation)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn coalesced_resize_never_replaces_a_complete_fact_with_an_unobserved_candidate() {
        let mut events: MacWindowPendingObservationEvents<u8> =
            MacWindowPendingObservationEvents::default();
        let state_event = MacWindowObservationEvent::State(MacWindowStateEvent::new(
            MacWindowStateEventSource::Resized,
            MacWindowStateExpectation::new(false, true),
        ));
        events.record(MacWindowPendingObservationEvent::observed(state_event, 7));
        events.record(MacWindowPendingObservationEvent::unobserved(state_event));

        assert_eq!(events.events.len(), 1);
        assert_eq!(events.events[0].observation, Some(7));

        events.record(MacWindowPendingObservationEvent::observed(state_event, 8));
        assert_eq!(events.events.len(), 1);
        assert_eq!(events.events[0].observation, Some(8));
    }

    #[test]
    fn unresolved_fullscreen_terminals_use_latest_wins_without_duplicate_final_callbacks() {
        let mut events: MacWindowPendingObservationEvents<()> =
            MacWindowPendingObservationEvents::default();
        events.record(MacWindowPendingObservationEvent::unobserved(
            MacWindowObservationEvent::Fullscreen(MacFullscreenTransitionTerminal::Entered),
        ));
        events.record(MacWindowPendingObservationEvent::unobserved(
            MacWindowObservationEvent::Active(MacWindowActiveEvent::ResignedKey),
        ));
        events.record(MacWindowPendingObservationEvent::unobserved(
            MacWindowObservationEvent::Fullscreen(MacFullscreenTransitionTerminal::Exited),
        ));

        assert_eq!(events.fullscreen_terminal_count(), 1);
        assert_eq!(
            events
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                MacWindowObservationEvent::Active(MacWindowActiveEvent::ResignedKey),
                MacWindowObservationEvent::Fullscreen(MacFullscreenTransitionTerminal::Exited),
            ]
        );
        assert_eq!(
            events
                .into_effect_batches(())
                .into_iter()
                .filter(|batch| {
                    matches!(
                        batch.event.map(|event| event.kind),
                        Some(MacWindowObservationEvent::Fullscreen(_))
                    )
                })
                .count(),
            1
        );
    }

    #[test]
    fn observed_fullscreen_terminals_keep_their_own_complete_facts() {
        let mut events: MacWindowPendingObservationEvents<u8> =
            MacWindowPendingObservationEvents::default();
        events.record(MacWindowPendingObservationEvent::observed(
            MacWindowObservationEvent::Fullscreen(MacFullscreenTransitionTerminal::Entered),
            1,
        ));
        events.record(MacWindowPendingObservationEvent::observed(
            MacWindowObservationEvent::Fullscreen(MacFullscreenTransitionTerminal::Exited),
            2,
        ));

        assert_eq!(events.fullscreen_terminal_count(), 2);
        assert_eq!(
            events
                .events
                .iter()
                .map(|event| event.observation)
                .collect::<Vec<_>>(),
            vec![Some(1), Some(2)]
        );
        assert_eq!(
            events
                .into_effect_batches(2)
                .into_iter()
                .map(|batch| batch.observation)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn observation_commit_waits_for_the_target_topology_generation() {
        let mut coordinator = MacWindowObservationCommitCoordinator::default();
        let first_epoch = coordinator
            .request(
                4,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::Active(MacWindowActiveEvent::BecameKey),
                )),
            )
            .unwrap();

        assert_eq!(coordinator.target_for_job(first_epoch), Some(4));
        assert!(coordinator.commit(first_epoch, 3).is_none());
        assert_eq!(coordinator.target_for_job(first_epoch), Some(4));

        let replacement_epoch = coordinator.request(5, None).unwrap();
        assert_ne!(replacement_epoch, first_epoch);
        assert_eq!(coordinator.target_for_job(first_epoch), None);
        assert_eq!(coordinator.target_for_job(replacement_epoch), Some(5));

        let events = coordinator.commit(replacement_epoch, 5).unwrap();
        assert_eq!(
            events
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![MacWindowObservationEvent::Active(
                MacWindowActiveEvent::BecameKey
            )]
        );
        assert!(coordinator.commit(replacement_epoch, 5).is_none());
        assert!(coordinator.pending_events.events.is_empty());
    }

    #[test]
    fn paused_observation_commit_rearms_without_dropping_typed_events() {
        let mut coordinator = MacWindowObservationCommitCoordinator::default();
        let first_epoch = coordinator
            .request(
                8,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::Fullscreen(
                        MacFullscreenTransitionTerminal::FailedToEnter,
                    ),
                )),
            )
            .unwrap();
        assert_eq!(
            coordinator.request(
                8,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::Active(MacWindowActiveEvent::BecameKey),
                )),
            ),
            None
        );

        coordinator.pause(first_epoch);
        assert_eq!(coordinator.target_for_job(first_epoch), None);

        let rearmed_epoch = coordinator.request(8, None).unwrap();
        assert_ne!(rearmed_epoch, first_epoch);
        let events = coordinator.commit(rearmed_epoch, 8).unwrap();
        assert_eq!(events.fullscreen_terminal_count(), 1);
        assert_eq!(
            events
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                MacWindowObservationEvent::Fullscreen(
                    MacFullscreenTransitionTerminal::FailedToEnter,
                ),
                MacWindowObservationEvent::Active(MacWindowActiveEvent::BecameKey),
            ]
        );
        assert!(coordinator.commit(rearmed_epoch, 8).is_none());
    }

    #[test]
    fn observation_commit_retries_with_bounded_delayed_backoff() {
        let mut coordinator = MacWindowObservationCommitCoordinator::default();
        let job_epoch = coordinator.request(2, None).unwrap();
        let delays = (0..7)
            .map(|_| coordinator.retry_delay(job_epoch).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(
            delays,
            vec![
                Duration::from_millis(16),
                Duration::from_millis(64),
                Duration::from_millis(250),
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ]
        );

        let replacement_epoch = coordinator.request(3, None).unwrap();
        assert_eq!(
            coordinator.retry_delay(replacement_epoch),
            Some(Duration::from_millis(16))
        );
    }

    #[test]
    fn observation_commit_preserves_active_and_state_edges_and_coalesces_moves() {
        let mut coordinator = MacWindowObservationCommitCoordinator::default();
        let job_epoch = coordinator
            .request(
                3,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::Active(MacWindowActiveEvent::BecameKey),
                )),
            )
            .unwrap();
        assert_eq!(
            coordinator.request(
                3,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::State(MacWindowStateEvent::new(
                        MacWindowStateEventSource::Resized,
                        MacWindowStateExpectation::new(false, true),
                    )),
                )),
            ),
            None
        );
        assert_eq!(
            coordinator.request(
                3,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::Active(MacWindowActiveEvent::ResignedKey),
                )),
            ),
            None
        );
        assert_eq!(
            coordinator.request(
                3,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::State(MacWindowStateEvent::new(
                        MacWindowStateEventSource::Miniaturized,
                        MacWindowStateExpectation::new(true, false),
                    )),
                )),
            ),
            None
        );
        assert_eq!(
            coordinator.request(
                3,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::Moved,
                )),
            ),
            None
        );
        assert_eq!(
            coordinator.request(
                3,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::Moved,
                )),
            ),
            None
        );

        let events = coordinator.commit(job_epoch, 3).unwrap();
        assert_eq!(events.last_active_event_index(), Some(2));
        assert!(events.has_window_state_event());
        assert!(events.has_moved_event());
        assert_eq!(
            events
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                MacWindowObservationEvent::Active(MacWindowActiveEvent::BecameKey),
                MacWindowObservationEvent::State(MacWindowStateEvent::new(
                    MacWindowStateEventSource::Resized,
                    MacWindowStateExpectation::new(false, true),
                )),
                MacWindowObservationEvent::Active(MacWindowActiveEvent::ResignedKey),
                MacWindowObservationEvent::State(MacWindowStateEvent::new(
                    MacWindowStateEventSource::Miniaturized,
                    MacWindowStateExpectation::new(true, false),
                )),
                MacWindowObservationEvent::Moved,
            ]
        );
    }

    #[test]
    fn closing_cancels_pending_observation_work_and_events() {
        let mut coordinator = MacWindowObservationCommitCoordinator::default();
        let job_epoch = coordinator
            .request(
                6,
                Some(MacWindowPendingObservationEvent::unobserved(
                    MacWindowObservationEvent::Active(MacWindowActiveEvent::ResignedKey),
                )),
            )
            .unwrap();

        coordinator.cancel();

        assert_eq!(coordinator.target_for_job(job_epoch), None);
        assert!(coordinator.pending_events.events.is_empty());
        assert!(coordinator.commit(job_epoch, 6).is_none());
    }

    #[test]
    fn renderer_geometry_uses_frame_callback_size_until_a_complete_fact_commits() {
        let initial = MacRendererGeometry {
            content_size: size(px(800.0), px(600.0)),
            scale_factor: 2.0,
        };
        let new_size = size(px(1440.0), px(900.0));
        let resized = renderer_geometry_for_frame_size(initial, new_size);

        assert_eq!(resized.content_size, new_size);
        assert_eq!(resized.scale_factor, initial.scale_factor);
        assert!(resized.differs_from(initial));
        assert!(!initial.differs_from(initial));
    }

    #[test]
    fn fullscreen_delegate_selectors_cover_success_and_failure_terminals() {
        let cases = [
            (
                sel!(windowDidEnterFullScreen:),
                MacFullscreenTransitionTerminal::Entered,
            ),
            (
                sel!(windowDidExitFullScreen:),
                MacFullscreenTransitionTerminal::Exited,
            ),
            (
                sel!(windowDidFailToEnterFullScreen:),
                MacFullscreenTransitionTerminal::FailedToEnter,
            ),
            (
                sel!(windowDidFailToExitFullScreen:),
                MacFullscreenTransitionTerminal::FailedToExit,
            ),
        ];

        for (selector, terminal) in cases {
            assert_eq!(
                fullscreen_terminal_for_delegate_selector(selector),
                Some(terminal)
            );
        }
        assert_eq!(
            fullscreen_terminal_for_delegate_selector(sel!(description)),
            None
        );
    }

    #[test]
    fn observation_delegate_selectors_map_to_typed_events() {
        assert_eq!(
            active_event_for_delegate_selector(sel!(windowDidBecomeKey:)),
            Some(MacWindowActiveEvent::BecameKey)
        );
        assert_eq!(
            active_event_for_delegate_selector(sel!(windowDidResignKey:)),
            Some(MacWindowActiveEvent::ResignedKey)
        );
        assert!(MacWindowActiveEvent::BecameKey.is_active());
        assert!(!MacWindowActiveEvent::ResignedKey.is_active());

        assert_eq!(
            state_event_for_delegate_selector(sel!(windowDidResize:)),
            Some(MacWindowStateEventSource::Resized)
        );
        assert_eq!(
            state_event_for_delegate_selector(sel!(windowDidMiniaturize:)),
            Some(MacWindowStateEventSource::Miniaturized)
        );
        assert_eq!(
            state_event_for_delegate_selector(sel!(windowDidDeminiaturize:)),
            Some(MacWindowStateEventSource::Deminiaturized)
        );
        assert_eq!(active_event_for_delegate_selector(sel!(description)), None);
        assert_eq!(state_event_for_delegate_selector(sel!(description)), None);
    }

    #[test]
    fn fullscreen_terminals_clear_transition_and_restore_titlebar_policy() {
        let cases = [
            (
                MacFullscreenTransition::Entering,
                MacFullscreenTransitionTerminal::Entered,
                true,
            ),
            (
                MacFullscreenTransition::Exiting,
                MacFullscreenTransitionTerminal::Exited,
                false,
            ),
            (
                MacFullscreenTransition::Entering,
                MacFullscreenTransitionTerminal::FailedToEnter,
                false,
            ),
            (
                MacFullscreenTransition::Exiting,
                MacFullscreenTransitionTerminal::FailedToExit,
                true,
            ),
        ];

        for (pending, terminal, is_fullscreen) in cases {
            let mut transition = Some(pending);
            assert!(terminal.finish(&mut transition));
            assert_eq!(transition, None);
            assert_eq!(terminal.is_fullscreen(), is_fullscreen);
            assert_eq!(terminal.titlebar_appears_transparent(true), !is_fullscreen);
            assert!(!terminal.titlebar_appears_transparent(false));
        }

        let mut mismatched_transition = Some(MacFullscreenTransition::Entering);
        let mut published_side_effects = 0;
        if MacFullscreenTransitionTerminal::FailedToExit.finish(&mut mismatched_transition) {
            published_side_effects += 1;
        }
        assert_eq!(
            mismatched_transition,
            Some(MacFullscreenTransition::Entering)
        );
        assert_eq!(published_side_effects, 0);
    }

    #[test]
    fn creation_projection_separates_first_appearance_from_lifetime_activation() {
        let restore_bounds = restore_bounds();

        let windowed = MacWindowCreationProjection::new(
            WindowBounds::Windowed(restore_bounds),
            &WindowKind::Normal,
            true,
            true,
            WindowActivationPolicy::default(),
        );
        assert_eq!(windowed.bounds, restore_bounds);
        assert_eq!(windowed.state, MacWindowCreationState::Windowed);
        assert_eq!(windowed.restore_bounds, restore_bounds);
        assert!(windowed.accepts_pointer_input);
        assert!(windowed.focus_on_appearing);
        assert_eq!(
            windowed.activation_policy,
            WindowActivationPolicy::default()
        );
        assert!(!windowed.topmost);
        assert!(windowed.taskbar_visible);

        let maximized = MacWindowCreationProjection::new(
            WindowBounds::Maximized(restore_bounds),
            &WindowKind::Floating,
            false,
            false,
            WindowActivationPolicy {
                accepts_activation: true,
                focus_on_click: false,
            },
        );
        assert_eq!(maximized.bounds, restore_bounds);
        assert_eq!(maximized.state, MacWindowCreationState::Maximized);
        assert_eq!(maximized.restore_bounds, restore_bounds);
        assert!(!maximized.accepts_pointer_input);
        assert!(!maximized.focus_on_appearing);
        assert_eq!(
            maximized.activation_policy,
            WindowActivationPolicy {
                accepts_activation: true,
                focus_on_click: false,
            }
        );
        assert!(maximized.topmost);
        assert!(!maximized.taskbar_visible);

        let fullscreen = MacWindowCreationProjection::new(
            WindowBounds::Fullscreen(restore_bounds),
            &WindowKind::Normal,
            true,
            false,
            WindowActivationPolicy {
                accepts_activation: false,
                focus_on_click: true,
            },
        );
        assert_eq!(fullscreen.state, MacWindowCreationState::Fullscreen);
        assert_eq!(fullscreen.restore_bounds, restore_bounds);
        assert!(!fullscreen.activation_policy.accepts_activation);
        assert!(fullscreen.activation_policy.focus_on_click);
    }

    #[test]
    fn toplevel_creation_preserves_all_activation_policy_pairs_atomically() {
        for accepts_activation in [false, true] {
            for focus_on_click in [false, true] {
                let requested = WindowActivationPolicy {
                    accepts_activation,
                    focus_on_click,
                };
                let projection = MacWindowCreationProjection::new(
                    WindowBounds::Windowed(restore_bounds()),
                    &WindowKind::Normal,
                    true,
                    false,
                    requested,
                );

                assert_eq!(projection.activation_policy, requested);
                assert_eq!(projection.requires_nonactivating_panel(), !focus_on_click);
                assert_eq!(projection.becomes_key_only_if_needed(), !focus_on_click);
                assert!(!projection.panel_hides_on_deactivate());
                assert_eq!(
                    macos_click_can_activate(projection.activation_policy),
                    focus_on_click
                );
            }
        }
    }

    #[test]
    fn initial_presentation_tracks_automatic_tabbing() {
        let regular = MacInitialPresentation {
            show: true,
            dialog: false,
            allows_automatic_window_tabbing: false,
            state: MacWindowCreationState::Windowed,
            mapped: false,
            completed: false,
        };
        assert!(!regular.should_apply_automatic_tabbing());

        let tabbed = MacInitialPresentation {
            allows_automatic_window_tabbing: true,
            ..regular
        };
        assert!(tabbed.should_apply_automatic_tabbing());
    }

    #[test]
    fn quiescence_after_transient_show_rejects_commit_but_preserves_compensation() {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        struct NativeSideEffects {
            attached_to_owner: bool,
            visible: bool,
            level: NSInteger,
        }

        let prior = NativeSideEffects {
            attached_to_owner: false,
            visible: false,
            level: 7,
        };
        let mut after_show = NativeSideEffects {
            attached_to_owner: true,
            visible: true,
            level: 19,
        };
        let is_closed = false;
        let interaction_is_quiesced = true;

        assert!(
            MacNativeWindowHandleRequirement::InteractionAdmitted
                .accepts_lifecycle(is_closed, false),
            "the child must be admitted before the synchronous show callback"
        );
        assert!(
            !MacNativeWindowHandleRequirement::InteractionAdmitted
                .accepts_lifecycle(is_closed, interaction_is_quiesced),
            "the presentation commit must reject a synchronously quiesced child"
        );
        assert!(
            MacNativeWindowHandleRequirement::ExactLive
                .accepts_lifecycle(is_closed, interaction_is_quiesced),
            "the live exact child must retain rollback authority after quiescence"
        );

        if MacNativeWindowHandleRequirement::ExactLive
            .accepts_lifecycle(is_closed, interaction_is_quiesced)
        {
            after_show = prior;
        }
        assert_eq!(after_show, prior);

        assert!(
            !MacNativeWindowHandleRequirement::ExactLive
                .accepts_lifecycle(true, interaction_is_quiesced),
            "a closed child must not be resurrected by compensation"
        );
    }

    #[test]
    fn non_toplevel_kinds_do_not_project_unsupported_native_states() {
        let projection = MacWindowCreationProjection::new(
            WindowBounds::Fullscreen(restore_bounds()),
            &WindowKind::PopUp,
            true,
            true,
            WindowActivationPolicy::default(),
        );

        assert_eq!(projection.state, MacWindowCreationState::Windowed);
        assert_eq!(projection.bounds, restore_bounds());
        assert!(!projection.focus_on_appearing);
        assert_eq!(
            projection.activation_policy,
            WindowActivationPolicy {
                accepts_activation: false,
                focus_on_click: false,
            }
        );
        assert!(projection.topmost);
        assert!(!projection.taskbar_visible);
        assert!(projection.panel_hides_on_deactivate());

        let dialog = MacWindowCreationProjection::new(
            WindowBounds::Maximized(restore_bounds()),
            &WindowKind::Dialog,
            true,
            false,
            WindowActivationPolicy {
                accepts_activation: true,
                focus_on_click: false,
            },
        );
        assert_eq!(dialog.state, MacWindowCreationState::Windowed);
        assert_eq!(dialog.activation_policy, WindowActivationPolicy::default());
        assert!(!dialog.topmost);
        assert!(!dialog.taskbar_visible);
        assert!(dialog.panel_hides_on_deactivate());
        assert!(dialog.focus_on_appearing);
    }

    #[test]
    fn background_projection_covers_opaque_alpha_and_blur_creation() {
        let opaque = MacWindowBackgroundProjection::new(WindowBackgroundAppearance::Opaque);
        assert!(opaque.native_opaque);
        assert!(!opaque.renderer_transparent);
        assert_eq!(opaque.background_alpha, 1.0);
        assert!(!opaque.blur_enabled);

        let transparent =
            MacWindowBackgroundProjection::new(WindowBackgroundAppearance::Transparent);
        assert!(!transparent.native_opaque);
        assert!(transparent.renderer_transparent);
        assert_eq!(transparent.background_alpha, 0.0001);
        assert!(!transparent.blur_enabled);

        let blurred = MacWindowBackgroundProjection::new(WindowBackgroundAppearance::Blurred);
        assert!(!blurred.native_opaque);
        assert!(blurred.renderer_transparent);
        assert!(blurred.blur_enabled);

        for appearance in [
            WindowBackgroundAppearance::MicaBackdrop,
            WindowBackgroundAppearance::MicaAltBackdrop,
        ] {
            let projection = MacWindowBackgroundProjection::new(appearance);
            assert_eq!(
                projection.appearance,
                WindowBackgroundAppearance::Transparent
            );
            assert!(!projection.native_opaque);
            assert!(projection.renderer_transparent);
            assert!(!projection.blur_enabled);
        }
    }
}
