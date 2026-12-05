//! Typed focus, key, and mouse encoding through the pinned Ghostty API.

use super::{
    state::{EncodedKey, FocusEvent, KeyModifiers, MouseAction, MouseButton, NamedKey},
    sys,
    terminal::check,
};
use crate::{Error, Result};
use std::{ffi::c_void, mem::size_of, ptr};
use termtrace_model::value::ByteString;

/// Encode one focus transition with the pinned terminal encoder.
///
/// # Errors
///
/// Returns an error when the pinned encoder rejects the event.
pub fn encode_focus(event: FocusEvent) -> Result<ByteString> {
    let event = match event {
        FocusEvent::In => sys::GhosttyFocusEvent_GHOSTTY_FOCUS_GAINED,
        FocusEvent::Out => sys::GhosttyFocusEvent_GHOSTTY_FOCUS_LOST,
    };

    let mut required = 0;
    let first = unsafe { sys::ghostty_focus_encode(event, ptr::null_mut(), 0, &raw mut required) };

    if first != sys::GhosttyResult_GHOSTTY_OUT_OF_SPACE && first != 0 {
        check("size encoded focus event", first)?;
    }

    let mut output = vec![0_u8; required];
    let mut written = 0;
    check("encode focus event", unsafe {
        sys::ghostty_focus_encode(event, output.as_mut_ptr(), output.len(), &raw mut written)
    })?;
    output.truncate(written);

    return Ok(ByteString::new(output));
}

pub(super) fn encode_key(
    terminal: sys::GhosttyTerminal,
    key: NamedKey,
    modifiers: KeyModifiers,
) -> Result<EncodedKey> {
    let (physical_key, text) = physical_key(key)?;
    // Ghostty borrows the UTF-8 pointer until encoding finishes, so the buffer must outlive both
    // encoder calls below.
    let produced = text.map(|[unshifted]| {
        return (
            unshifted,
            [if modifiers.shift { unshifted.to_ascii_uppercase() } else { unshifted }],
        );
    });

    let mut encoder = ptr::null_mut();
    check("create key encoder", unsafe {
        sys::ghostty_key_encoder_new(ptr::null(), &raw mut encoder)
    })?;
    let encoder = KeyEncoderGuard(encoder);
    check("configure key encoder from terminal", unsafe {
        sys::ghostty_key_encoder_set_from_terminal(encoder.0, terminal)
    })?;

    let option_as_alt = sys::GhosttyOptionAsAlt_GHOSTTY_OPTION_AS_ALT_FALSE;
    check("set key encoder option-as-alt", unsafe {
        sys::ghostty_key_encoder_set(
            encoder.0,
            sys::GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
            (&raw const option_as_alt).cast::<c_void>(),
        )
    })?;

    let mut event = ptr::null_mut();
    check("create key event", unsafe {
        sys::ghostty_key_event_new(ptr::null(), &raw mut event)
    })?;
    let event = KeyEventGuard(event);
    check("set key event action", unsafe {
        sys::ghostty_key_event_set_action(event.0, sys::GhosttyKeyAction_GHOSTTY_KEY_ACTION_PRESS)
    })?;
    check("set key event key", unsafe {
        sys::ghostty_key_event_set_key(event.0, physical_key)
    })?;
    check("set key event modifiers", unsafe {
        sys::ghostty_key_event_set_mods(event.0, modifier_bits(modifiers))
    })?;

    if let Some((unshifted, produced)) = produced.as_ref() {
        check("set key event text", unsafe {
            sys::ghostty_key_event_set_utf8(
                event.0,
                sys::GhosttyString {
                    ptr: produced.as_ptr(),
                    len: produced.len(),
                },
            )
        })?;
        check("set key event unshifted codepoint", unsafe {
            sys::ghostty_key_event_set_unshifted_codepoint(event.0, u32::from(*unshifted))
        })?;

        if modifiers.shift {
            check("set key event consumed modifiers", unsafe {
                sys::ghostty_key_event_set_consumed_mods(
                    event.0,
                    modifier_bits(KeyModifiers {
                        shift: true,
                        ..KeyModifiers::default()
                    }),
                )
            })?;
        }
    }

    let mut required = 0;
    let first = unsafe {
        sys::ghostty_key_encoder_encode(encoder.0, event.0, ptr::null_mut(), 0, &raw mut required)
    };

    if first != sys::GhosttyResult_GHOSTTY_OUT_OF_SPACE && first != 0 {
        check("size encoded key", first)?;
    }

    if required == 0 {
        return Ok(EncodedKey {
            data: ByteString::new(Vec::new()),
            encoder: "libghostty-key-encoder-v1".to_owned(),
        });
    }

    let mut output = vec![0_u8; required];
    let mut written = 0;
    check("encode key", unsafe {
        sys::ghostty_key_encoder_encode(
            encoder.0,
            event.0,
            output.as_mut_ptr(),
            output.len(),
            &raw mut written,
        )
    })?;
    output.truncate(written);

    return Ok(EncodedKey {
        data: ByteString::new(output),
        encoder: "libghostty-key-encoder-v1".to_owned(),
    });
}

pub(super) fn encode_mouse(
    terminal: sys::GhosttyTerminal,
    action: MouseAction,
    button: Option<MouseButton>,
    column: u16,
    row: u16,
    cols: u16,
    rows: u16,
    pixel_width: u16,
    pixel_height: u16,
) -> Result<ByteString> {
    if cols == 0 || rows == 0 || column >= cols || row >= rows {
        return Err(Error::GhosttyVt {
            operation: "validate mouse cell",
            result: sys::GhosttyResult_GHOSTTY_INVALID_VALUE,
        });
    }

    let cell_width = pixel_width.checked_div(cols).unwrap_or(0).max(1);
    let cell_height = pixel_height.checked_div(rows).unwrap_or(0).max(1);
    let mut encoder = ptr::null_mut();
    check("create mouse encoder", unsafe {
        sys::ghostty_mouse_encoder_new(ptr::null(), &raw mut encoder)
    })?;
    let encoder = MouseEncoderGuard(encoder);
    check("configure mouse encoder from terminal", unsafe {
        sys::ghostty_mouse_encoder_set_from_terminal(encoder.0, terminal)
    })?;

    let size = sys::GhosttyMouseEncoderSize {
        size: size_of::<sys::GhosttyMouseEncoderSize>(),
        screen_width: u32::from(pixel_width),
        screen_height: u32::from(pixel_height),
        cell_width: u32::from(cell_width),
        cell_height: u32::from(cell_height),
        padding_top: 0,
        padding_bottom: 0,
        padding_right: 0,
        padding_left: 0,
    };

    check("set mouse encoder size", unsafe {
        sys::ghostty_mouse_encoder_set(
            encoder.0,
            sys::GhosttyMouseEncoderOption_GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
            (&raw const size).cast::<c_void>(),
        )
    })?;

    let mut event = ptr::null_mut();
    check("create mouse event", unsafe {
        sys::ghostty_mouse_event_new(ptr::null(), &raw mut event)
    })?;
    let event = MouseEventGuard(event);
    let action = match action {
        MouseAction::Press => sys::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS,
        MouseAction::Release => sys::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_RELEASE,
        MouseAction::Motion => sys::GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_MOTION,
    };

    let button = button.map(|button| {
        return match button {
            MouseButton::Left => sys::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT,
            MouseButton::Middle => sys::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE,
            MouseButton::Right => sys::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT,
            MouseButton::WheelUp => sys::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FOUR,
            MouseButton::WheelDown => sys::GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FIVE,
        };
    });

    let position = sys::GhosttyMousePosition {
        x: (f32::from(column) + 0.5) * f32::from(cell_width),
        y: (f32::from(row) + 0.5) * f32::from(cell_height),
    };

    check("set mouse event action", unsafe {
        sys::ghostty_mouse_event_set_action(event.0, action)
    })?;

    // A null button is pointer motion with no button held; the encoder's event starts
    // with no button, so only a pressed button needs to be recorded.
    if let Some(button) = button {
        check("set mouse event button", unsafe {
            sys::ghostty_mouse_event_set_button(event.0, button)
        })?;
    }

    check("set mouse event position", unsafe {
        sys::ghostty_mouse_event_set_position(event.0, position)
    })?;

    let mut required = 0;
    let first = unsafe {
        sys::ghostty_mouse_encoder_encode(encoder.0, event.0, ptr::null_mut(), 0, &raw mut required)
    };

    if first != sys::GhosttyResult_GHOSTTY_OUT_OF_SPACE && first != 0 {
        check("size encoded mouse event", first)?;
    }

    let mut output = vec![0_u8; required];
    let mut written = 0;
    check("encode mouse event", unsafe {
        sys::ghostty_mouse_encoder_encode(
            encoder.0,
            event.0,
            output.as_mut_ptr(),
            output.len(),
            &raw mut written,
        )
    })?;
    output.truncate(written);

    return Ok(ByteString::new(output));
}

struct KeyEncoderGuard(sys::GhosttyKeyEncoder);

impl Drop for KeyEncoderGuard {
    fn drop(&mut self) {
        unsafe { sys::ghostty_key_encoder_free(self.0) };
    }
}

struct KeyEventGuard(sys::GhosttyKeyEvent);

impl Drop for KeyEventGuard {
    fn drop(&mut self) {
        unsafe { sys::ghostty_key_event_free(self.0) };
    }
}

struct MouseEncoderGuard(sys::GhosttyMouseEncoder);

impl Drop for MouseEncoderGuard {
    fn drop(&mut self) {
        unsafe { sys::ghostty_mouse_encoder_free(self.0) };
    }
}

struct MouseEventGuard(sys::GhosttyMouseEvent);

impl Drop for MouseEventGuard {
    fn drop(&mut self) {
        unsafe { sys::ghostty_mouse_event_free(self.0) };
    }
}

fn physical_key(key: NamedKey) -> Result<(sys::GhosttyKey, Option<[u8; 1]>)> {
    let value = match key {
        NamedKey::Enter => sys::GhosttyKey_GHOSTTY_KEY_ENTER,
        NamedKey::Escape => sys::GhosttyKey_GHOSTTY_KEY_ESCAPE,
        NamedKey::Tab => sys::GhosttyKey_GHOSTTY_KEY_TAB,
        NamedKey::Backspace => sys::GhosttyKey_GHOSTTY_KEY_BACKSPACE,
        NamedKey::Delete => sys::GhosttyKey_GHOSTTY_KEY_DELETE,
        NamedKey::Insert => sys::GhosttyKey_GHOSTTY_KEY_INSERT,
        NamedKey::Home => sys::GhosttyKey_GHOSTTY_KEY_HOME,
        NamedKey::End => sys::GhosttyKey_GHOSTTY_KEY_END,
        NamedKey::PageUp => sys::GhosttyKey_GHOSTTY_KEY_PAGE_UP,
        NamedKey::PageDown => sys::GhosttyKey_GHOSTTY_KEY_PAGE_DOWN,
        NamedKey::ArrowUp => sys::GhosttyKey_GHOSTTY_KEY_ARROW_UP,
        NamedKey::ArrowDown => sys::GhosttyKey_GHOSTTY_KEY_ARROW_DOWN,
        NamedKey::ArrowLeft => sys::GhosttyKey_GHOSTTY_KEY_ARROW_LEFT,
        NamedKey::ArrowRight => sys::GhosttyKey_GHOSTTY_KEY_ARROW_RIGHT,
        NamedKey::Function(number) if (1..=24).contains(&number) => {
            return Ok((sys::GhosttyKey_GHOSTTY_KEY_F1 + u32::from(number - 1), None));
        }
        NamedKey::Letter(letter) => {
            if let Ok(byte) = u8::try_from(letter)
                && byte.is_ascii_alphabetic()
            {
                let lower = byte.to_ascii_lowercase();
                let index = u32::from(lower - b'a');

                return Ok((sys::GhosttyKey_GHOSTTY_KEY_A + index, Some([lower])));
            }

            return Err(Error::GhosttyVt {
                operation: "validate semantic key",
                result: sys::GhosttyResult_GHOSTTY_INVALID_VALUE,
            });
        }
        NamedKey::Function(_) => {
            return Err(Error::GhosttyVt {
                operation: "validate semantic key",
                result: sys::GhosttyResult_GHOSTTY_INVALID_VALUE,
            });
        }
    };

    return Ok((value, None));
}

fn modifier_bits(modifiers: KeyModifiers) -> sys::GhosttyMods {
    let mut bits = 0_u16;

    if modifiers.shift {
        bits |= 1;
    }

    if modifiers.control {
        bits |= 1 << 1;
    }

    if modifiers.alt {
        bits |= 1 << 2;
    }

    if modifiers.super_key {
        bits |= 1 << 3;
    }

    return bits;
}

#[cfg(test)]
mod tests;
