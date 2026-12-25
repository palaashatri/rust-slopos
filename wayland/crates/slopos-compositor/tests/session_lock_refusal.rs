// Copyright (c) 2026 Palaash Atri
// SPDX-License-Identifier: MIT

//! Real client/server exchange over a socket for a refused ext-session-lock.
//!
//! The server side is a minimal state that refuses every lock, so every lock
//! object is a non-owner. The refusal path it calls is the same
//! `refuse_lock_request` that the DRM compositor uses.

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use slopos_compositor::session_lock_refusal::{refuse_lock_request, InertLockSurface};
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1,
    ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
    ext_session_lock_v1::{self, ExtSessionLockV1},
};
use smithay::reexports::wayland_server::{
    backend::{ClientData, ClientId, DisconnectReason},
    protocol::{
        wl_compositor::{self, WlCompositor},
        wl_output::WlOutput,
        wl_surface::{self, WlSurface},
    },
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New,
};
use smithay::wayland::session_lock::{
    LockSurface, SessionLockHandler, SessionLockManagerGlobalData, SessionLockManagerState,
    SessionLockState, SessionLocker,
};

use wayland_client::{
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_compositor as client_compositor, wl_output as client_output, wl_registry,
        wl_surface as client_surface,
    },
    Connection, Dispatch as ClientDispatch, QueueHandle,
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1 as ClientManager,
    ext_session_lock_surface_v1::ExtSessionLockSurfaceV1 as ClientLockSurface,
    ext_session_lock_v1::{self as client_lock, ExtSessionLockV1 as ClientLock},
};

struct Server {
    lock_state: SessionLockManagerState,
    unlock_calls: u32,
}

impl SessionLockHandler for Server {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        // Refuse: dropping the locker sends `finished` to the client.
        drop(confirmation);
    }

    fn unlock(&mut self) {
        self.unlock_calls += 1;
    }

    fn new_surface(&mut self, _surface: LockSurface, _output: WlOutput) {
        panic!("no lock is granted in this test, so no lock surface can be owned");
    }
}

smithay::reexports::wayland_server::delegate_global_dispatch!(Server: [
    ExtSessionLockManagerV1: SessionLockManagerGlobalData
] => SessionLockManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Server: [
    ExtSessionLockManagerV1: ()
] => SessionLockManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Server: [
    ExtSessionLockSurfaceV1: smithay::wayland::session_lock::ExtLockSurfaceUserData
] => SessionLockManagerState);

impl Dispatch<ExtSessionLockV1, SessionLockState> for Server {
    fn request(
        state: &mut Self,
        client: &Client,
        lock: &ExtSessionLockV1,
        request: ext_session_lock_v1::Request,
        data: &SessionLockState,
        dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        // Mirrors the production gate: `destroy` is forwarded, anything else
        // from a non-owner goes to the refusal helper.
        if matches!(request, ext_session_lock_v1::Request::Destroy) {
            <SessionLockManagerState as Dispatch<ExtSessionLockV1, SessionLockState, Server>>::request(
                state, client, lock, request, data, dhandle, data_init,
            );
            return;
        }
        refuse_lock_request(request, data_init);
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, InertLockSurface> for Server {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _surface: &ExtSessionLockSurfaceV1,
        _request: ext_session_lock_surface_v1::Request,
        _data: &InertLockSurface,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl GlobalDispatch<WlCompositor, ()> for Server {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WlCompositor>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WlCompositor, ()> for Server {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _compositor: &WlCompositor,
        request: wl_compositor::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_compositor::Request::CreateSurface { id } = request {
            data_init.init(id, ());
        }
    }
}

impl Dispatch<WlSurface, ()> for Server {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _surface: &WlSurface,
        _request: wl_surface::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl GlobalDispatch<WlOutput, ()> for Server {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WlOutput>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WlOutput, ()> for Server {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _output: &WlOutput,
        _request: smithay::reexports::wayland_server::protocol::wl_output::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

struct NoClientData;

impl ClientData for NoClientData {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

#[derive(Default)]
struct Peer {
    finished: bool,
}

impl ClientDispatch<wl_registry::WlRegistry, GlobalListContents> for Peer {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl ClientDispatch<ClientLock, ()> for Peer {
    fn event(
        state: &mut Self,
        _: &ClientLock,
        event: client_lock::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let client_lock::Event::Finished = event {
            state.finished = true;
        }
    }
}

delegate_noop!(Peer: ignore ClientManager);
delegate_noop!(Peer: ignore ClientLockSurface);
delegate_noop!(Peer: ignore client_compositor::WlCompositor);
delegate_noop!(Peer: ignore client_surface::WlSurface);
delegate_noop!(Peer: ignore client_output::WlOutput);

/// Lock, get refused, then ask for a lock surface and unlock anyway, the way
/// a refused second locker may before it sees `finished`.
fn run_refused_locker(conn: Connection) -> Result<Peer, Box<dyn std::error::Error + Send + Sync>> {
    let (globals, mut queue) = registry_queue_init::<Peer>(&conn)?;
    let qh = queue.handle();
    let manager: ClientManager = globals.bind(&qh, 1..=1, ())?;
    let compositor: client_compositor::WlCompositor = globals.bind(&qh, 1..=6, ())?;
    let output: client_output::WlOutput = globals.bind(&qh, 1..=4, ())?;

    let mut peer = Peer::default();
    let lock = manager.lock(&qh, ());
    queue.roundtrip(&mut peer)?;
    if !peer.finished {
        return Err("a refused lock was not told it finished".into());
    }

    let surface = compositor.create_surface(&qh, ());
    let _lock_surface = lock.get_lock_surface(&surface, &output, &qh, ());
    lock.unlock_and_destroy();
    queue.roundtrip(&mut peer)?;
    Ok(peer)
}

#[test]
fn refused_lock_surface_request_initialises_an_inert_object_and_unlock_is_ignored() {
    let mut display: Display<Server> = Display::new().expect("display");
    let mut dh = display.handle();
    let lock_state = SessionLockManagerState::new::<Server, _>(&dh, |_: &Client| true);
    let mut server = Server {
        lock_state,
        unlock_calls: 0,
    };
    let _ = dh.create_global::<Server, WlCompositor, ()>(6, ());
    let _ = dh.create_global::<Server, WlOutput, ()>(4, ());

    let (server_side, client_side) = UnixStream::pair().expect("socket pair");
    dh.insert_client(server_side, Arc::new(NoClientData))
        .expect("insert client");

    let peer_thread = thread::spawn(move || {
        let conn = Connection::from_socket(client_side).expect("client connection");
        run_refused_locker(conn)
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    while !peer_thread.is_finished() {
        assert!(
            Instant::now() < deadline,
            "the refused locker did not finish"
        );
        display
            .dispatch_clients(&mut server)
            .expect("server dispatch");
        display.flush_clients().expect("server flush");
        thread::sleep(Duration::from_millis(1));
    }
    display
        .dispatch_clients(&mut server)
        .expect("server dispatch");

    let peer = peer_thread
        .join()
        .expect("client thread panicked")
        .expect("refused locker protocol flow");
    assert!(peer.finished);
    assert_eq!(
        server.unlock_calls, 0,
        "a non-owner unlock_and_destroy must not unlock the session"
    );
}
