//! macOS Touch Bar live audio-reactive OLED animation bridge.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum TouchBarState {
    Hidden = 0,
    Recording = 1,
    Transcribing = 2,
    Processing = 3,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn handy_touchbar_set_state(state: i32);
    fn handy_touchbar_update_levels(levels: *const f32, len: usize);
}

pub fn set_state(state: TouchBarState) {
    #[cfg(target_os = "macos")]
    // SAFETY: `handy_touchbar_set_state` dispatches AppKit Touch Bar presentation
    // onto the main queue and accepts all `TouchBarState` discriminant values.
    unsafe {
        handy_touchbar_set_state(state as i32);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
    }
}

pub fn update_levels(levels: &[f32]) {
    #[cfg(target_os = "macos")]
    {
        if !levels.is_empty() {
            // SAFETY: `levels` is a valid slice of `levels.len()` f32 elements and
            // `handy_touchbar_update_levels` copies them synchronously under a lock.
            unsafe {
                handy_touchbar_update_levels(levels.as_ptr(), levels.len());
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = levels;
    }
}
