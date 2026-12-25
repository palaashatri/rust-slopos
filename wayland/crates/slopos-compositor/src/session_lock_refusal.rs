// Copyright (c) 2026 Palaash Atri
// SPDX-License-Identifier: MIT

//! Handling of ext-session-lock requests from a lock object that does not
//! hold the session.
//!
//! Every Wayland request that carries a `new_id` must initialise that object,
//! or wayland-backend panics while the client is still connected. A refused
//! lock is told `finished` but may still send `get_lock_surface` before it
//! sees the event, so that request gets an inert surface object here.
//!
//! Why no other request is dropped: `ext-session-lock-v1.xml` (wayland-protocols
//! 0.32, staging) has exactly two `new_id` arguments: `ext_session_lock_manager_v1.lock`
//! (line 68), which smithay's manager dispatch always initialises before calling the
//! handler, and `ext_session_lock_v1.get_lock_surface` (line 206), handled here.
//! `ext_session_lock_surface_v1` has none. `destroy` and `unlock_and_destroy` take no
//! `new_id`, so ignoring them cannot leave an object uninitialised.

use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::Request;
use smithay::reexports::wayland_server::{DataInit, Dispatch};
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_surface_v1::ExtSessionLockSurfaceV1;

/// User data of a lock surface handed out by a refused lock object. It has no
/// output and ignores every request.
#[derive(Debug, Default, Clone, Copy)]
pub struct InertLockSurface;

/// Handle a request from a lock object that does not hold the session.
///
/// `destroy` is not handled here: the caller forwards it so the object is
/// released as usual. `unlock_and_destroy` is ignored, because only the owner
/// may unlock.
pub fn refuse_lock_request<D>(request: Request, data_init: &mut DataInit<'_, D>)
where
    D: Dispatch<ExtSessionLockSurfaceV1, InertLockSurface> + 'static,
{
    match request {
        Request::GetLockSurface { id, .. } => {
            data_init.init(id, InertLockSurface);
        }
        // Only the owner may unlock; the caller forwards `destroy` itself.
        Request::Destroy | Request::UnlockAndDestroy => {}
        _ => {}
    }
}
