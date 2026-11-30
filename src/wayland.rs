use std::{collections::HashMap, io, os::fd::AsRawFd, sync::Arc};

use event::EventQueue;
use orbclient::{Color, rect::Rect};
use smithay::{
    input::{Seat, SeatHandler, SeatState},
    reexports::wayland_server::protocol::wl_shm::Format,
    wayland::{
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, Damage,
            SurfaceAttributes, with_states,
        },
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            XdgToplevelSurfaceData,
        },
        shm::{ShmHandler, ShmState, with_buffer_contents},
    },
};
use smithay::{
    reexports::wayland_server::{
        BindError, Client, Display, ListeningSocket,
        backend::{ClientData, ClientId, DisconnectReason, InitError},
        protocol::{
            wl_buffer::WlBuffer, wl_callback::WlCallback, wl_seat::WlSeat, wl_surface::WlSurface,
        },
    },
    wayland::shm::BufferData,
};

use crate::{
    core::{Orbital, Source},
    window::WindowId,
};

#[derive(Default)]
struct WaylandClientData {
    compositor_state: CompositorClientState,
}

impl ClientData for WaylandClientData {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

pub struct WaylandState {
    pub(crate) compositor_state: CompositorState,
    pub(crate) shm_state: ShmState,
    pub(crate) xdg_shell_state: XdgShellState,
    pub(crate) seat_state: SeatState<Orbital>,
    pub(crate) wl_windows: HashMap<WindowId, ToplevelSurface>,
    pub(crate) wl_callbacks: Vec<WlCallback>,
}

pub struct WaylandDisplay {
    display: Display<Orbital>,
    socket: ListeningSocket,
}

impl WaylandDisplay {
    pub fn new() -> io::Result<(Self, WaylandState)> {
        let display = Display::<Orbital>::new().map_err(|e| match e {
            InitError::Io(e) => e,
            InitError::NoWaylandLib => panic!("no wayland lib"),
        })?;
        let mut seat_state = SeatState::new();
        let dh = display.handle();
        let _seat: Seat<Orbital> = seat_state.new_wl_seat(&dh, "orbital");
        let state = WaylandState {
            compositor_state: CompositorState::new::<Orbital>(&dh),
            shm_state: ShmState::new::<Orbital>(&dh, vec![]),
            xdg_shell_state: XdgShellState::new::<Orbital>(&dh),
            seat_state,
            wl_windows: HashMap::new(),
            wl_callbacks: Vec::new(),
        };
        let socket = ListeningSocket::bind_auto("wayland", 0..32).map_err(|e| match e {
            BindError::Io(e) => e,
            e => panic!("{}", e),
        })?;
        Ok((Self { display, socket }, state))
    }

    pub fn bind(&mut self, event_queue: &EventQueue<Source>) -> io::Result<()> {
        if let Some(name) = self.socket.socket_name() {
            unsafe { std::env::set_var("WAYLAND_DISPLAY", name) };
        }
        event_queue.subscribe(
            self.socket.as_raw_fd() as usize,
            Source::WaylandSocket,
            event::EventFlags::READ,
        )?;
        event_queue.subscribe(
            self.display.backend().poll_fd().as_raw_fd() as usize,
            Source::WaylandDisplay,
            event::EventFlags::READ,
        )?;
        Ok(())
    }

    pub fn handle_socket(&mut self) -> io::Result<()> {
        while let Some(stream) = self.socket.accept()? {
            self.display
                .handle()
                .insert_client(stream, Arc::new(WaylandClientData::default()))
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    pub fn handle_display(&mut self, orbital: &mut Orbital) -> io::Result<()> {
        self.display.dispatch_clients(orbital)?;
        orbital.handle_after()?;
        self.display.flush_clients()?;
        Ok(())
    }
}

impl CompositorHandler for Orbital {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.wayland.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<WaylandClientData>()
            .unwrap()
            .compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        with_states(surface, |states| {
            let Some(&win_id) = states.data_map.get::<WindowId>() else {
                return;
            };

            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let current = attrs.current();

            self.wayland
                .wl_callbacks
                .extend(current.frame_callbacks.drain(..));

            let damages: Vec<Rect> = current
                .damage
                .drain(..)
                .map(|d| match d {
                    Damage::Buffer(r) => {
                        Rect::new(r.loc.x, r.loc.y, r.size.w as u32, r.size.h as u32)
                    }
                    Damage::Surface(r) => {
                        Rect::new(r.loc.x, r.loc.y, r.size.w as u32, r.size.h as u32)
                    }
                })
                .collect();

            if let Some(BufferAssignment::NewBuffer(buffer)) = current.buffer.take() {
                let _ = with_buffer_contents(&buffer, |ptr, len, spec| {
                    let _ = self.handler.handle_window_resize(
                        win_id,
                        Some(spec.width as u32),
                        Some(spec.height as u32),
                    );
                    if let Ok(dst) = self.handler.handle_window_map(win_id, false) {
                        copy_shm_to_orbital(ptr, len, spec, dst);
                    }
                });
                buffer.release();

                let damage_opt = if damages.is_empty() {
                    None
                } else {
                    Some(damages)
                };
                let _ = self.handler.handle_window_sync(win_id, damage_opt);
            }
        });
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        let win_id = with_states(surface, |states| states.data_map.get::<WindowId>().copied());
        if let Some(id) = win_id {
            if self.wayland.wl_windows.remove(&id).is_some() {
                self.handler.handle_window_close(id);
            }
        }
    }
}

impl BufferHandler for Orbital {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for Orbital {
    fn shm_state(&self) -> &ShmState {
        &self.wayland.shm_state
    }
}

impl XdgShellHandler for Orbital {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.wayland.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        if let Ok(win_id) = self
            .handler
            .handle_window_new(-1, -1, 640, 480, "r", String::new())
        {
            with_states(surface.wl_surface(), |states| {
                states.data_map.insert_if_missing(|| win_id);
            });
            self.wayland.wl_windows.insert(win_id, surface.clone());
        }
        surface.send_configure();
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let win_id = with_states(surface.wl_surface(), |states| {
            states.data_map.get::<WindowId>().copied()
        });
        if let Some(id) = win_id {
            self.wayland.wl_windows.remove(&id);
            self.handler.handle_window_close(id);
        }
    }

    fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}
    fn grab(&mut self, _surface: PopupSurface, _seat: WlSeat, _serial: smithay::utils::Serial) {}
    fn reposition_request(
        &mut self,
        _surface: PopupSurface,
        _positioner: PositionerState,
        _token: u32,
    ) {
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        let (win_id, title) = with_states(surface.wl_surface(), |states| {
            let win_id = states.data_map.get::<WindowId>().copied();
            let title = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().unwrap().title.clone());
            (win_id, title)
        });

        if let (Some(id), Some(title)) = (win_id, title) {
            let _ = self.handler.handle_window_title(id, title);
        }
    }
}

impl SeatHandler for Orbital {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.wayland.seat_state
    }
}
smithay::delegate_compositor!(Orbital);
smithay::delegate_shm!(Orbital);
smithay::delegate_xdg_shell!(Orbital);
smithay::delegate_seat!(Orbital);

fn copy_shm_to_orbital(ptr: *const u8, len: usize, spec: BufferData, dst: &mut [Color]) {
    let (Ok(w), Ok(h), Ok(stride), Ok(offset)) = (
        usize::try_from(spec.width),
        usize::try_from(spec.height),
        usize::try_from(spec.stride),
        usize::try_from(spec.offset),
    ) else {
        return;
    };
    let (Some(row_bytes), Some(src_end), Some(dst_len)) = (
        w.checked_mul(4),
        h.checked_mul(stride).and_then(|n| offset.checked_add(n)),
        w.checked_mul(h),
    ) else {
        return;
    };
    if stride < row_bytes || src_end > len || dst_len > dst.len() {
        return;
    }

    // TODO: Allow orbclient::ImageRef from BufferData to avoid this
    unsafe {
        let src = ptr.add(offset);
        let dst = dst.as_mut_ptr().cast::<u8>();
        if stride == row_bytes {
            core::ptr::copy_nonoverlapping(src, dst, h * row_bytes);
        } else {
            for y in 0..h {
                core::ptr::copy_nonoverlapping(
                    src.add(y * stride),
                    dst.add(y * row_bytes),
                    row_bytes,
                );
            }
        }
    }

    if matches!(spec.format, Format::Xrgb8888) {
        for px in &mut dst[..dst_len] {
            px.data |= 0xFF00_0000;
        }
    }
}
