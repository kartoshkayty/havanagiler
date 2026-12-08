use crate::timestamp_ms;
use anyhow::{Context, Result};
use rustix::fs::{MemfdFlags, memfd_create};
use std::{fs::File, io::Write, os::fd::AsFd};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{
        wl_keyboard::{KeyState, KeymapFormat},
        wl_seat::WlSeat,
    },
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use xkbcommon::xkb;

const KEY_LEFTCTRL: u32 = 29; // Linux evdev keycode (XKB keycode minus 8).

pub(crate) struct Keyboard<'a> {
    conn: &'a Connection,
    device: ZwpVirtualKeyboardV1,
    ctrl_mask: u32,
    ctrl_pressed: bool,
}

impl<'a> Keyboard<'a> {
    pub(crate) fn new<D: Dispatch<ZwpVirtualKeyboardV1, ()> + 'static>(
        conn: &'a Connection,
        manager: &ZwpVirtualKeyboardManagerV1,
        seat: &WlSeat,
        qh: &QueueHandle<D>,
    ) -> Result<Self> {
        // Use a known mapping for the virtual keyboard, independent of the physical layout.
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_ENVIRONMENT_NAMES);
        let keymap = xkb::Keymap::new_from_names(
            &ctx,
            "evdev",
            "pc105",
            "us",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .context("could not compile the virtual keyboard's XKB keymap")?;
        let ctrl_mask = 1_u32
            .checked_shl(keymap.mod_get_index(xkb::MOD_NAME_CTRL))
            .context("virtual keyboard keymap has no Control modifier")?;
        let mut text = keymap
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
            .into_bytes();
        text.push(0); // Wayland expects a NUL-terminated keymap.
        let size = u32::try_from(text.len()).context("virtual keyboard keymap is too large")?;
        let fd = memfd_create("havanagiler-keymap", MemfdFlags::CLOEXEC)
            .context("could not allocate the virtual keyboard's keymap file")?;
        let mut file = File::from(fd);
        file.write_all(&text)
            .context("could not write the XKB keymap")?;

        let device = manager.create_virtual_keyboard(seat, qh, ());
        device.keymap(KeymapFormat::XkbV1 as u32, file.as_fd(), size);
        Ok(Self {
            conn,
            device,
            ctrl_mask,
            ctrl_pressed: false,
        })
    }

    pub(crate) fn set_ctrl(&mut self, pressed: bool) -> Result<()> {
        let (state, mask) = if pressed {
            (KeyState::Pressed, self.ctrl_mask)
        } else {
            (KeyState::Released, 0)
        };
        self.device.key(timestamp_ms(), KEY_LEFTCTRL, state as u32);
        // The key event and Wayland modifier state are separate protocol requests.
        self.device.modifiers(mask, 0, 0, 0);
        self.ctrl_pressed |= pressed;
        self.conn
            .flush()
            .context("could not send the Control key state")?;
        self.ctrl_pressed = pressed;
        Ok(())
    }
}

impl Drop for Keyboard<'_> {
    fn drop(&mut self) {
        if self.ctrl_pressed {
            let _ = self.set_ctrl(false);
        }
        self.device.destroy();
        let _ = self.conn.flush();
    }
}
