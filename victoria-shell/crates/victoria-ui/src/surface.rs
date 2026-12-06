//! Fractional scale (`wp_fractional_scale_v1`) and `wp_viewporter` for layer
//! surfaces.
//!
//! With both globals the surface keeps `buffer_scale = 1`, renders a buffer of
//! `round(logical × scale120 / 120)` physical pixels and sets the viewport
//! destination to the logical size. Without them, the integer scale announced
//! by the compositor is used with `wl_surface.set_buffer_scale`.

use smithay_client_toolkit::reexports::client::{
    globals::GlobalList, protocol::wl_surface::WlSurface, Connection, Dispatch, Proxy, QueueHandle,
};
pub use smithay_client_toolkit::reexports::protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
pub use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use victoria_common::layout::physical;

/// Receives the preferred scale of a surface, in 1/120 units.
pub trait ScaleHandler: Sized {
    fn preferred_scale(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &WlSurface,
        scale120: u32,
    );
}

/// User data of a fractional-scale object: the surface it describes.
#[derive(Debug, Clone)]
pub struct ScaleData {
    pub surface: WlSurface,
}

/// The two optional globals.
#[derive(Debug, Default)]
pub struct ScaleGlobals {
    fractional: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,
}

impl ScaleGlobals {
    pub fn bind<D>(globals: &GlobalList, qh: &QueueHandle<D>) -> ScaleGlobals
    where
        D: Dispatch<WpFractionalScaleManagerV1, ()> + Dispatch<WpViewporter, ()> + 'static,
    {
        ScaleGlobals {
            fractional: globals.bind(qh, 1..=1, ()).ok(),
            viewporter: globals.bind(qh, 1..=1, ()).ok(),
        }
    }

    /// Fractional rendering needs both protocols.
    pub fn fractional(&self) -> bool {
        self.fractional.is_some() && self.viewporter.is_some()
    }

    /// A bare viewport, e.g. to stretch a 1×1 buffer over a whole output.
    pub fn viewport<D>(&self, surface: &WlSurface, qh: &QueueHandle<D>) -> Option<WpViewport>
    where
        D: Dispatch<WpViewport, ()> + 'static,
    {
        self.viewporter
            .as_ref()
            .map(|v| v.get_viewport(surface, qh, ()))
    }

    /// Attach scale tracking to a new surface.
    pub fn attach<D>(&self, surface: &WlSurface, qh: &QueueHandle<D>) -> SurfaceScale
    where
        D: Dispatch<WpFractionalScaleV1, ScaleData> + Dispatch<WpViewport, ()> + 'static,
    {
        let (fractional, viewport) = match (&self.fractional, &self.viewporter) {
            (Some(manager), Some(viewporter)) => (
                Some(manager.get_fractional_scale(
                    surface,
                    qh,
                    ScaleData {
                        surface: surface.clone(),
                    },
                )),
                Some(viewporter.get_viewport(surface, qh, ())),
            ),
            _ => (None, None),
        };
        SurfaceScale {
            fractional,
            viewport,
            scale120: 120,
        }
    }
}

/// Scale state of one surface.
#[derive(Debug)]
pub struct SurfaceScale {
    fractional: Option<WpFractionalScaleV1>,
    viewport: Option<WpViewport>,
    /// Current scale in 1/120 units (120 = 1.0, 160 = 4/3).
    pub scale120: u32,
}

impl SurfaceScale {
    pub fn is_fractional(&self) -> bool {
        self.fractional.is_some()
    }

    /// Integer scale from `wl_surface.preferred_buffer_scale` / output
    /// enter; ignored once the fractional protocol drives the scale.
    pub fn set_integer(&mut self, factor: i32) -> bool {
        if self.is_fractional() {
            return false;
        }
        let new = (factor.max(1) as u32) * 120;
        let changed = new != self.scale120;
        self.scale120 = new;
        changed
    }

    pub fn set_fractional(&mut self, scale120: u32) -> bool {
        let new = scale120.max(1);
        let changed = new != self.scale120;
        self.scale120 = new;
        changed
    }

    /// Physical buffer size for a logical size.
    pub fn buffer_size(&self, logical_w: u32, logical_h: u32) -> (u32, u32) {
        if self.viewport.is_some() {
            (
                physical(logical_w, self.scale120),
                physical(logical_h, self.scale120),
            )
        } else {
            let f = (self.scale120 / 120).max(1);
            (logical_w * f, logical_h * f)
        }
    }

    /// Floating scale factor used for drawing.
    pub fn factor(&self) -> f32 {
        if self.viewport.is_some() {
            self.scale120 as f32 / 120.0
        } else {
            (self.scale120 / 120).max(1) as f32
        }
    }

    /// Configure the surface for the next attached buffer.
    pub fn apply(&self, surface: &WlSurface, logical_w: u32, logical_h: u32) {
        match &self.viewport {
            Some(viewport) => {
                surface.set_buffer_scale(1);
                viewport.set_destination(logical_w as i32, logical_h as i32);
            }
            None => surface.set_buffer_scale((self.scale120 / 120).max(1) as i32),
        }
    }
}

impl Drop for SurfaceScale {
    fn drop(&mut self) {
        if let Some(f) = self.fractional.take() {
            f.destroy();
        }
        if let Some(v) = self.viewport.take() {
            v.destroy();
        }
    }
}

impl<D> Dispatch<WpFractionalScaleManagerV1, (), D> for ScaleGlobals
where
    D: Dispatch<WpFractionalScaleManagerV1, ()>,
{
    fn event(
        _: &mut D,
        _: &WpFractionalScaleManagerV1,
        _: <WpFractionalScaleManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
    }
}

impl<D> Dispatch<WpViewporter, (), D> for ScaleGlobals
where
    D: Dispatch<WpViewporter, ()>,
{
    fn event(
        _: &mut D,
        _: &WpViewporter,
        _: <WpViewporter as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
    }
}

impl<D> Dispatch<WpViewport, (), D> for ScaleGlobals
where
    D: Dispatch<WpViewport, ()>,
{
    fn event(
        _: &mut D,
        _: &WpViewport,
        _: <WpViewport as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
    }
}

impl<D> Dispatch<WpFractionalScaleV1, ScaleData, D> for ScaleGlobals
where
    D: Dispatch<WpFractionalScaleV1, ScaleData> + ScaleHandler,
{
    fn event(
        state: &mut D,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        data: &ScaleData,
        conn: &Connection,
        qh: &QueueHandle<D>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.preferred_scale(conn, qh, &data.surface, scale);
        }
    }
}

/// Route the scale protocols of `$ty` to [`ScaleGlobals`].
#[macro_export]
macro_rules! delegate_scale {
    ($ty:ty) => {
        $crate::sctk::reexports::client::delegate_dispatch!($ty: [
            $crate::surface::WpFractionalScaleManagerV1: ()
        ] => $crate::surface::ScaleGlobals);
        $crate::sctk::reexports::client::delegate_dispatch!($ty: [
            $crate::surface::WpViewporter: ()
        ] => $crate::surface::ScaleGlobals);
        $crate::sctk::reexports::client::delegate_dispatch!($ty: [
            $crate::surface::WpViewport: ()
        ] => $crate::surface::ScaleGlobals);
        $crate::sctk::reexports::client::delegate_dispatch!($ty: [
            $crate::surface::WpFractionalScaleV1: $crate::surface::ScaleData
        ] => $crate::surface::ScaleGlobals);
    };
}
