//! b-terminal(#632): sets the color space of the `CAMetalLayer` under a window's view to sRGB, so that a GPU renderer
//! that draws sRGB values can leave the surface's color space alone and let the compositor convert sRGB to the display
//! (as Ghostty does for `window-colorspace = srgb`). wgpu/raw-window-metal create the `CAMetalLayer` (it may be a
//! sublayer of the view's root layer), so this walks the layer tree. The app sees a safe function in `platform::macos`.
//!
//! wgpu rewrites the layer's color space on every `Surface::configure`, so the caller applies this after each configure.

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, msg_send_id, Encode, Encoding};
use objc2_app_kit::{NSScreen, NSView};
use objc2_foundation::{MainThreadMarker, NSArray, NSPoint, NSRect, NSSize};

use super::monitor::get_display_id;

/// `CGColorSpaceRef`, with the encoding the Objective-C runtime reports for it (`^{CGColorSpace=}`).
#[repr(transparent)]
#[derive(Clone, Copy)]
struct CGColorSpaceRef(*mut c_void);

// SAFETY: `CGColorSpaceRef` is a pointer to the opaque struct `CGColorSpace`, so this is its Objective-C encoding.
unsafe impl Encode for CGColorSpaceRef {
    const ENCODING: Encoding = Encoding::Pointer(&Encoding::Struct("CGColorSpace", &[]));
}

/// How deep the layer tree is searched. raw-window-metal puts the metal layer directly under (or as) the root layer.
const MAX_DEPTH: usize = 4;

/// Sets the color space of every `CAMetalLayer` at or under the layer of `ns_view` to sRGB. Returns `true` when at
/// least one layer was found and set. Returns `false` (and changes nothing) off the main thread, for a null view, or
/// when no metal layer exists yet.
///
/// The caller guarantees that `ns_view` is null or points to a live `NSView` (the pointer comes from the window).
pub fn set_metal_layer_srgb(ns_view: *mut c_void) -> bool {
    if ns_view.is_null() || MainThreadMarker::new().is_none() {
        return false;
    }
    let Some(metal) = AnyClass::get("CAMetalLayer") else {
        return false;
    };
    // SAFETY: `kCGColorSpaceSRGB` is a constant string owned by CoreGraphics; `CGColorSpaceCreateWithName` has no other
    // preconditions and returns a +1 reference (or null), released below.
    let space = unsafe { CGColorSpaceCreateWithName(core_graphics::color_space::kCGColorSpaceSRGB as *const c_void) };
    if space.is_null() {
        return false;
    }
    // SAFETY: the caller guarantees `ns_view` is a live `NSView`; `layer` is a plain getter on the main thread.
    let root: Option<Retained<AnyObject>> = unsafe { msg_send_id![ns_view as *mut AnyObject, layer] };
    let applied = root.is_some_and(|root| apply(&root, metal, CGColorSpaceRef(space), 0));
    // SAFETY: `space` is the +1 reference created above; `setColorspace:` retains what it keeps.
    unsafe { CFRelease(space) };
    applied
}

fn apply(layer: &AnyObject, metal: &AnyClass, space: CGColorSpaceRef, depth: usize) -> bool {
    for_each_metal_layer(layer, metal, depth, &mut |layer| {
        // SAFETY: `CAMetalLayer` has `setColorspace:(CGColorSpaceRef)`; `space` is a valid color space.
        let () = unsafe { msg_send![layer, setColorspace: space] };
    })
}

/// Calls `f` for every `CAMetalLayer` at or under `layer`. Returns `true` when there was at least one.
fn for_each_metal_layer(layer: &AnyObject, metal: &AnyClass, depth: usize, f: &mut dyn FnMut(&AnyObject)) -> bool {
    let mut found = false;
    // SAFETY: `layer` is a live `CALayer`; `isKindOfClass:` takes a class and returns BOOL.
    let is_metal: bool = unsafe { msg_send![layer, isKindOfClass: metal] };
    if is_metal {
        f(layer);
        found = true;
    }
    if depth < MAX_DEPTH {
        // SAFETY: `sublayers` returns nil or an `NSArray` of `CALayer`s.
        let subs: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send_id![layer, sublayers] };
        if let Some(subs) = subs {
            for sub in subs.iter() {
                found |= for_each_metal_layer(&sub, metal, depth + 1, f);
            }
        }
    }
    found
}

/// A color space this process owns (+1), released on drop.
struct OwnedColorSpace(*mut c_void);

impl OwnedColorSpace {
    fn new(space: *mut c_void) -> Option<Self> {
        (!space.is_null()).then_some(Self(space))
    }

    fn srgb() -> Option<Self> {
        // SAFETY: as in `set_metal_layer_srgb`.
        Self::new(unsafe { CGColorSpaceCreateWithName(core_graphics::color_space::kCGColorSpaceSRGB as *const c_void) })
    }

    fn of_display(display: u32) -> Option<Self> {
        // SAFETY: takes any display id and returns a +1 reference or null.
        Self::new(unsafe { CGDisplayCopyColorSpace(display) })
    }

    fn equals(&self, other: CGColorSpaceRef) -> bool {
        // SAFETY: both are non-null CoreFoundation objects.
        !other.0.is_null() && unsafe { CFEqual(self.0, other.0) } != 0
    }
}

impl Drop for OwnedColorSpace {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the +1 reference taken in `new`.
        unsafe { CFRelease(self.0) };
    }
}

fn layer_color_space(layer: &AnyObject) -> CGColorSpaceRef {
    // SAFETY: `CAMetalLayer` has the getter `colorspace`, which returns a borrowed `CGColorSpaceRef` or null.
    unsafe { msg_send![layer, colorspace] }
}

fn root_layer(view: &NSView) -> Option<Retained<AnyObject>> {
    // SAFETY: `layer` is a plain getter on a live `NSView`.
    unsafe { msg_send_id![view, layer] }
}

/// The display of the screen the view's window is on, or the main display (no window yet, or off every screen).
/// The CPU path (softbuffer) does the same when it creates its surface; later, when it finds no screen, it keeps the
/// previous color space, while this falls back to the main display.
fn display_of(view: &NSView) -> u32 {
    let screen: Option<Retained<NSScreen>> = view.window().and_then(|window| window.screen());
    // SAFETY: no preconditions.
    screen.map_or_else(|| unsafe { CGMainDisplayID() }, |screen| get_display_id(&screen))
}

/// Sets the color space of every `CAMetalLayer` at or under the layer of `ns_view` to the color space of the display
/// the window is on, so that the layer is tagged and the values go to the screen unconverted (ADR-009 for the GPU
/// path). A layer that already has an equal color space is left alone. Returns `false` (and changes nothing) off the
/// main thread, for a null view, when the display gives no color space, or when no metal layer exists.
///
/// The caller guarantees that `ns_view` is null or points to a live `NSView`.
pub fn set_metal_layer_screen_color_space(ns_view: *mut c_void) -> bool {
    if ns_view.is_null() || MainThreadMarker::new().is_none() {
        return false;
    }
    let Some(metal) = AnyClass::get("CAMetalLayer") else {
        return false;
    };
    // SAFETY: the caller guarantees `ns_view` is a live `NSView`, and we are on the main thread.
    let view: &NSView = unsafe { &*ns_view.cast() };
    let Some(space) = OwnedColorSpace::of_display(display_of(view)) else {
        return false;
    };
    root_layer(view).is_some_and(|root| {
        for_each_metal_layer(&root, metal, 0, &mut |layer| {
            if !space.equals(layer_color_space(layer)) {
                // SAFETY: as in `apply`.
                let () = unsafe { msg_send![layer, setColorspace: CGColorSpaceRef(space.0)] };
            }
        })
    })
}

/// What the color space of a `CAMetalLayer` is, as seen by the tests. The two flags are independent: on a machine
/// whose main display is sRGB, a tag can be both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerColorSpace {
    /// nil: not tagged.
    Untagged,
    /// Tagged. `main_display`: equal to the color space of the main display. `srgb`: equal to sRGB.
    Tagged { main_display: bool, srgb: bool },
}

/// An `NSView` with a layer that is in no window, so tests can configure a real GPU surface on it without showing
/// anything. `new` and every method that messages the view or its layers do nothing off the main thread, and a value
/// dropped off the main thread leaks its view.
pub struct DetachedMetalView {
    view: ManuallyDrop<Retained<NSView>>,
}

impl Drop for DetachedMetalView {
    fn drop(&mut self) {
        if MainThreadMarker::new().is_some() {
            // SAFETY: dropped once, here; `view` is not used afterwards.
            unsafe { ManuallyDrop::drop(&mut self.view) };
        }
    }
}

// SAFETY: a surface target must be `Send` and `Sync`. Off the main thread this type only reads the view's address:
// `new` fails there, the methods that message the view or its layers return early, and `drop` does not release it.
unsafe impl Send for DetachedMetalView {}
// SAFETY: see above.
unsafe impl Sync for DetachedMetalView {}

impl std::fmt::Debug for DetachedMetalView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DetachedMetalView")
    }
}

impl DetachedMetalView {
    pub fn new() -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(64.0, 64.0));
        // SAFETY: plain designated initializer on the main thread.
        let view = unsafe { NSView::initWithFrame(mtm.alloc::<NSView>(), frame) };
        view.setWantsLayer(true);
        Some(Self {
            view: ManuallyDrop::new(view),
        })
    }

    fn ptr(&self) -> *mut c_void {
        Retained::as_ptr(&self.view) as *mut c_void
    }

    /// Adds a bare `CAMetalLayer` under the view's layer (what wgpu does when it creates a surface).
    pub fn add_metal_layer(&self) -> bool {
        if MainThreadMarker::new().is_none() {
            return false;
        }
        let (Some(metal), Some(root)) = (AnyClass::get("CAMetalLayer"), root_layer(&self.view)) else {
            return false;
        };
        // SAFETY: `+[CALayer layer]` returns an autoreleased layer; `addSublayer:` retains it.
        let () = unsafe {
            let layer: Retained<AnyObject> = msg_send_id![metal, layer];
            msg_send![&*root, addSublayer: &*layer]
        };
        true
    }

    pub fn set_screen_color_space(&self) -> bool {
        set_metal_layer_screen_color_space(self.ptr())
    }

    pub fn set_srgb(&self) -> bool {
        set_metal_layer_srgb(self.ptr())
    }

    /// Removes the tag from every metal layer.
    pub fn clear_color_space(&self) {
        if MainThreadMarker::new().is_none() {
            return;
        }
        if let (Some(metal), Some(root)) = (AnyClass::get("CAMetalLayer"), root_layer(&self.view)) {
            for_each_metal_layer(&root, metal, 0, &mut |layer| {
                // SAFETY: `setColorspace:` accepts null.
                let () = unsafe { msg_send![layer, setColorspace: CGColorSpaceRef(std::ptr::null_mut())] };
            });
        }
    }

    /// One entry per metal layer under the view.
    pub fn layer_color_spaces(&self) -> Vec<LayerColorSpace> {
        let mut out = Vec::new();
        if MainThreadMarker::new().is_none() {
            return out;
        }
        // SAFETY: no preconditions.
        let main = OwnedColorSpace::of_display(unsafe { CGMainDisplayID() });
        let srgb = OwnedColorSpace::srgb();
        if let (Some(metal), Some(root)) = (AnyClass::get("CAMetalLayer"), root_layer(&self.view)) {
            for_each_metal_layer(&root, metal, 0, &mut |layer| {
                let space = layer_color_space(layer);
                out.push(if space.0.is_null() {
                    LayerColorSpace::Untagged
                } else {
                    LayerColorSpace::Tagged {
                        main_display: main.as_ref().is_some_and(|m| m.equals(space)),
                        srgb: srgb.as_ref().is_some_and(|s| s.equals(space)),
                    }
                });
            });
        }
        out
    }
}

#[cfg(feature = "rwh_06")]
impl rwh_06::HasWindowHandle for DetachedMetalView {
    fn window_handle(&self) -> Result<rwh_06::WindowHandle<'_>, rwh_06::HandleError> {
        let view = std::ptr::NonNull::new(self.ptr()).ok_or(rwh_06::HandleError::Unavailable)?;
        let raw = rwh_06::RawWindowHandle::AppKit(rwh_06::AppKitWindowHandle::new(view));
        // SAFETY: the view is retained by `self`, which the returned handle borrows.
        Ok(unsafe { rwh_06::WindowHandle::borrow_raw(raw) })
    }
}

#[cfg(feature = "rwh_06")]
impl rwh_06::HasDisplayHandle for DetachedMetalView {
    fn display_handle(&self) -> Result<rwh_06::DisplayHandle<'_>, rwh_06::HandleError> {
        Ok(rwh_06::DisplayHandle::appkit())
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorSpaceCreateWithName(name: *const c_void) -> *mut c_void;
    fn CGDisplayCopyColorSpace(display: u32) -> *mut c_void;
    fn CGMainDisplayID() -> u32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFEqual(a: *const c_void, b: *const c_void) -> u8;
}
