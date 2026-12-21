//! Window decorations, negotiated with `xdg-decoration` and KDE's legacy
//! `org_kde_kwin_server_decoration` (the only one GTK3 reads).
//!
//! Like other tiling compositors, Paw2 tells every app that binds either
//! protocol to leave decorating to the compositor, whatever
//! `appearance.titlebars` says: the setting only decides whether Paw2 then
//! draws a bar. Apps that bind neither (libadwaita, X11) draw their own, so no
//! window ever gets two bars.

use std::cell::Cell;

use smithay::{
    desktop::Window,
    reexports::{
        wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
        wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::{
            Mode as KdeMode, OrgKdeKwinServerDecoration,
        },
        wayland_server::{Resource, WEnum, protocol::wl_surface::WlSurface},
    },
    wayland::{
        compositor,
        shell::{
            kde::decoration::{KdeDecorationHandler, KdeDecorationState},
            xdg::{ToplevelSurface, decoration::XdgDecorationHandler},
        },
    },
};

use crate::state::Paw2;

/// On a surface that has a KDE decoration object: whether it is server-side.
struct KdeServerSide(Cell<bool>);

fn set_kde_server_side(surface: &WlSurface, server_side: bool) -> bool {
    compositor::with_states(surface, |states| {
        let flag = states.data_map.get_or_insert(|| KdeServerSide(Cell::new(false)));
        flag.0.replace(server_side) != server_side
    })
}

fn kde_server_side(surface: &WlSurface) -> bool {
    compositor::with_states(surface, |states| {
        states.data_map.get::<KdeServerSide>().is_some_and(|flag| flag.0.get())
    })
}

impl Paw2 {
    /// Tell `toplevel` Paw2 decorates it. Returns whether that changed.
    fn configure_decoration(&self, toplevel: &ToplevelSurface) -> bool {
        let changed = toplevel.with_pending_state(|state| {
            let changed = state.decoration_mode != Some(Mode::ServerSide);
            state.decoration_mode = Some(Mode::ServerSide);
            changed
        });
        // Before its first configure the mode simply rides along with it.
        if changed && toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
        changed
    }

    /// A decoration change only moves the layout when Paw2 draws bars.
    fn relayout_for_decoration(&mut self) {
        if self.config.appearance.titlebars {
            self.relayout(true);
        }
    }
}

/// Whether `window` left decorating to Paw2, through either protocol. Paw2
/// draws its titlebar only while `appearance.titlebars` is on.
pub(crate) fn has_titlebar(window: &Window) -> bool {
    window.toplevel().is_some_and(|toplevel| {
        toplevel.with_pending_state(|state| state.decoration_mode == Some(Mode::ServerSide))
            || kde_server_side(toplevel.wl_surface())
    })
}

impl XdgDecorationHandler for Paw2 {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        if self.configure_decoration(&toplevel) {
            self.relayout_for_decoration();
        }
    }

    /// Paw2 decides, whatever the app would prefer.
    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: Mode) {
        if self.configure_decoration(&toplevel) {
            self.relayout_for_decoration();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        if self.configure_decoration(&toplevel) {
            self.relayout_for_decoration();
        }
    }
}

impl KdeDecorationHandler for Paw2 {
    fn kde_decoration_state(&self) -> &KdeDecorationState {
        &self.kde_decoration_state
    }

    fn new_decoration(&mut self, surface: &WlSurface, _decoration: &OrgKdeKwinServerDecoration) {
        // The manager's default mode (Server) is already announced to the client.
        if set_kde_server_side(surface, true) {
            self.relayout_for_decoration();
        }
    }

    /// Always answer Server. GTK3 asks once and takes the answer, so this
    /// cannot ping-pong.
    fn request_mode(
        &mut self,
        surface: &WlSurface,
        decoration: &OrgKdeKwinServerDecoration,
        _mode: WEnum<KdeMode>,
    ) {
        decoration.mode(KdeMode::Server);
        if set_kde_server_side(surface, true) {
            self.relayout_for_decoration();
        }
    }

    fn release(&mut self, _decoration: &OrgKdeKwinServerDecoration, surface: &WlSurface) {
        if surface.is_alive() && set_kde_server_side(surface, false) {
            self.relayout_for_decoration();
        }
    }
}
