use crate::{Point, Rect, Stroke, keyboard::Keyboard, timestamp_ms};
use anyhow::{Context, Result, ensure};
use rustix::{
    fd::OwnedFd,
    fs::{FlockOperation, Mode, OFlags, flock, open},
    io::Errno,
};
use signal_hook::{
    consts::signal::{SIGHUP, SIGINT, SIGTERM},
    flag,
};
use std::{
    collections::BTreeMap,
    env,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_output::WlOutput, wl_pointer::ButtonState, wl_registry, wl_seat::WlSeat},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

const BTN_LEFT: u32 = 0x110; // Linux evdev button code
const MAX_STEP: f64 = 2.0;
const MOTION_PAUSE: Duration = Duration::from_millis(10);
const BUTTON_PAUSE: Duration = Duration::from_millis(50);

struct Output {
    proxy: WlOutput,
    name: Option<String>,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
}

impl Output {
    fn rect(&self) -> Option<Rect> {
        let (x, y) = self.position?;
        let (width, height) = self.size?;
        (width > 0 && height > 0).then_some(Rect {
            x,
            y,
            width,
            height,
        })
    }
}

#[derive(Default)]
struct State {
    outputs: BTreeMap<u32, Output>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            state.outputs.remove(&name);
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(id) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::Name { name } => output.name = Some(name),
            zxdg_output_v1::Event::LogicalPosition { x, y } => output.position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.size = Some((width, height))
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlOutput);
delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore ZxdgOutputManagerV1);
delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ignore ZwlrVirtualPointerV1);
delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ignore ZwpVirtualKeyboardV1);

#[derive(Debug, PartialEq)]
struct Mapping {
    // Shift from desktop-relative coordinates to output-relative coordinates.
    dx: f64,
    dy: f64,
    width: u32,
    height: u32,
}

fn map_region<T>(outputs: &[(Rect, T)], area: Rect) -> Option<(&T, Mapping)> {
    let left = outputs.iter().map(|(rect, _)| rect.x).min()?;
    let top = outputs.iter().map(|(rect, _)| rect.y).min()?;
    for (rect, output) in outputs {
        let dx = i64::from(left) - i64::from(rect.x);
        let dy = i64::from(top) - i64::from(rect.y);
        let x = i64::from(area.x) + dx;
        let y = i64::from(area.y) + dy;
        if x >= 0
            && y >= 0
            && x + i64::from(area.width) <= i64::from(rect.width)
            && y + i64::from(area.height) <= i64::from(rect.height)
        {
            return Some((
                output,
                Mapping {
                    dx: dx as f64,
                    dy: dy as f64,
                    width: rect.width as u32,
                    height: rect.height as u32,
                },
            ));
        }
    }
    None
}

fn check_interrupted(interrupted: &AtomicBool) -> Result<()> {
    ensure!(!interrupted.load(Ordering::Relaxed), "drawing interrupted");
    Ok(())
}

struct Mouse<'a> {
    conn: &'a Connection,
    device: ZwlrVirtualPointerV1,
    mapping: Mapping,
    pressed: bool,
}

impl Mouse<'_> {
    fn frame(&self) -> Result<()> {
        self.device.frame();
        self.conn
            .flush()
            .context("could not send virtual pointer events")
    }

    fn move_to(&self, p: Point) -> Result<()> {
        let x = (p.x + self.mapping.dx).round() as u32;
        let y = (p.y + self.mapping.dy).round() as u32;
        self.device.motion_absolute(
            timestamp_ms(),
            x,
            y,
            self.mapping.width,
            self.mapping.height,
        );
        self.frame()
    }

    fn button(&mut self, pressed: bool) -> Result<()> {
        let state = if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        self.device.button(timestamp_ms(), BTN_LEFT, state);
        self.pressed |= pressed;
        self.frame()?;
        self.pressed = pressed;
        Ok(())
    }

    // The pointer is already at the first vertex.
    fn draw(&mut self, stroke: &Stroke, interrupted: &AtomicBool) -> Result<()> {
        thread::sleep(BUTTON_PAUSE);
        check_interrupted(interrupted)?;
        self.button(true)?;
        thread::sleep(BUTTON_PAUSE);
        for edge in stroke.windows(2) {
            let (from, to) = (edge[0], edge[1]);
            let (dx, dy) = (to.x - from.x, to.y - from.y);
            let steps = (dx.hypot(dy) / MAX_STEP).ceil().max(1.0) as u32;
            for i in 1..=steps {
                check_interrupted(interrupted)?;
                let t = f64::from(i) / f64::from(steps);
                self.move_to(Point {
                    x: from.x + dx * t,
                    y: from.y + dy * t,
                })?;
                thread::sleep(MOTION_PAUSE);
            }
        }
        self.button(false)?;
        thread::sleep(BUTTON_PAUSE);
        Ok(())
    }
}

impl Drop for Mouse<'_> {
    fn drop(&mut self) {
        if self.pressed {
            let _ = self.button(false);
        }
        self.device.destroy();
        let _ = self.conn.flush();
    }
}

fn draw_star(
    mouse: &mut Mouse<'_>,
    keyboard: &mut Keyboard<'_>,
    [first, second]: &[Stroke; 2],
    interrupted: &AtomicBool,
) -> Result<()> {
    check_interrupted(interrupted)?;
    mouse.move_to(first[0])?;
    // Allow focus to follow the pointer before sending the key press.
    thread::sleep(BUTTON_PAUSE);
    check_interrupted(interrupted)?;
    keyboard.set_ctrl(true)?;
    mouse.draw(first, interrupted)?;
    check_interrupted(interrupted)?;
    mouse.move_to(second[0])?;
    mouse.draw(second, interrupted)?;
    keyboard.set_ctrl(false)
}

fn lock_drawing() -> Result<Option<OwnedFd>> {
    let dir = env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .context("XDG_RUNTIME_DIR is not set; run inside the Hyprland session")?;
    let file = open(
        PathBuf::from(dir).join("havanagiler.lock"),
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .context("could not open the drawing lock")?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(err) => Err(err).context("could not take the drawing lock"),
    }
}

pub(crate) fn run(area: Rect, strokes: Option<&[Stroke; 2]>) -> Result<()> {
    let _lock = if strokes.is_some() {
        let Some(lock) = lock_drawing()? else {
            return Ok(());
        };
        Some(lock)
    } else {
        None
    };

    let interrupted = Arc::new(AtomicBool::new(false));
    if strokes.is_some() {
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            flag::register(signal, Arc::clone(&interrupted))
                .context("could not install a drawing interruption handler")?;
        }
    }

    let conn = Connection::connect_to_env().context("could not connect to Wayland")?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&conn).context("could not discover Wayland globals")?;
    let qh = queue.handle();
    let manager: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 2..=2, ())
        .context("compositor does not provide zwlr_virtual_pointer_manager_v1 version 2")?;
    let keyboard_manager: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .context("compositor does not provide zwp_virtual_keyboard_manager_v1")?;
    let xdg_manager: ZxdgOutputManagerV1 = globals
        .bind(&qh, 2..=3, ())
        .context("compositor does not provide logical monitor geometry (xdg-output)")?;

    let global_list = globals.contents().clone_list();
    let seat_id = global_list
        .iter()
        .find(|global| global.interface == WlSeat::interface().name)
        .context("compositor does not provide a Wayland seat")?
        .name;
    let seat: WlSeat = globals.registry().bind(seat_id, 1, &qh, ());
    let mut state = State::default();
    for global in global_list {
        if global.interface != WlOutput::interface().name {
            continue;
        }
        let proxy = globals
            .registry()
            .bind(global.name, global.version.min(4), &qh, ());
        xdg_manager.get_xdg_output(&proxy, &qh, global.name);
        state.outputs.insert(
            global.name,
            Output {
                proxy,
                name: None,
                position: None,
                size: None,
            },
        );
    }
    queue
        .roundtrip(&mut state)
        .context("could not query monitor geometry")?;
    let outputs: Vec<_> = state
        .outputs
        .values()
        .filter_map(|o| Some((o.rect()?, o)))
        .collect();
    let (&output, mapping) = map_region(&outputs, area).with_context(|| {
        format!(
            "region {}x{} at ({}, {}) is not fully on one active monitor",
            area.width, area.height, area.x, area.y
        )
    })?;

    // Declare the keyboard first so error paths release the mouse before Ctrl.
    let mut keyboard = Keyboard::new(&conn, &keyboard_manager, &seat, &qh)?;
    let device =
        manager.create_virtual_pointer_with_output(Some(&seat), Some(&output.proxy), &qh, ());
    let mut mouse = Mouse {
        conn: &conn,
        device,
        mapping,
        pressed: false,
    };
    let output_name = output
        .name
        .clone()
        .unwrap_or_else(|| "unnamed output".to_string());
    queue
        .roundtrip(&mut state)
        .context("could not initialize the virtual input devices")?;
    let drawing = strokes.map_or(Ok(()), |strokes| {
        draw_star(&mut mouse, &mut keyboard, strokes, &interrupted)
    });
    drop(mouse);
    drop(keyboard);
    let synchronized = queue
        .roundtrip(&mut state)
        .context("Wayland did not process the virtual input requests");
    drawing?;
    synchronized?;
    if strokes.is_none() {
        println!(
            "OK: {}x{} at ({}, {}) is on {output_name}; virtual pointer and keyboard available.",
            area.width, area.height, area.x, area.y
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_bottom_left_region_to_the_left_monitor_even_with_a_negative_origin() {
        let left = Rect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let right = Rect { x: 0, ..left };
        let outputs = [(right, "right"), (left, "left")];
        let region = Rect {
            x: 0,
            y: 836,
            width: 244,
            height: 244,
        };
        assert_eq!(
            map_region(&outputs, region),
            Some((
                &"left",
                Mapping {
                    dx: 0.0,
                    dy: 0.0,
                    width: 1920,
                    height: 1080
                }
            ))
        );
        assert_eq!(
            map_region(&outputs, Rect { x: 2100, ..region })
                .unwrap()
                .1
                .dx,
            -1920.0
        );
        assert!(map_region(&outputs, Rect { x: 1900, ..region }).is_none());
        assert!(map_region(&outputs, Rect { y: 837, ..region }).is_none());
    }
}
