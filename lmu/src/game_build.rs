//! The game's build, from LMU's shared memory (the `LMU_Data` file mapping): `gameVersion` in its
//! `SharedMemoryGeneric`, as the plugin SDK's `SharedMemoryInterface.hpp` declares it. The web
//! API's `appBuild` gives the same number, but isn't documented.

use std::mem::{offset_of, size_of};

/// The start of the SDK's `SharedMemoryGeneric`, up to the field read. It starts the mapping
/// (`SharedMemoryLayout::data.generic`). `lmu.cpp` checks this layout against the header.
#[repr(C)]
struct SharedMemoryGeneric {
    /// `SharedMemoryEvent events[SME_MAX]`: 16 of a 32-bit enum
    events: [u32; 16],
    /// `long gameVersion`: 32 bits on Windows
    game_version: i32,
}

/// The build, or `None` if the mapping can't be read (the game isn't running, or predates it) or
/// holds no build. It's mapped read-only, read and closed again: a few system calls that don't
/// wait on the game, so it can run on the game's thread.
///
/// It's read without the SDK's lock. The plugin is called from the process that may hold it, so
/// taking it could wait forever (inferred, not documented). Reading without it, the worst is a
/// value being written, which `game_version` rejects unless it looks like a build.
pub fn read() -> Option<i64> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Memory::{FILE_MAP_READ, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile},
    };

    let name: Vec<u16> = "LMU_Data\0".encode_utf16().collect();
    let handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr()) };
    if handle.is_null() {
        return None;
    }
    // A view larger than the mapping fails, so the field is inside it when the view is there
    let view = unsafe {
        MapViewOfFile(
            handle,
            FILE_MAP_READ,
            0,
            0,
            size_of::<SharedMemoryGeneric>(),
        )
    };
    let raw = (!view.Value.is_null()).then(|| unsafe {
        // The view starts on a page, so the field is aligned. Volatile: another process writes it
        let field = view
            .Value
            .cast::<u8>()
            .add(offset_of!(SharedMemoryGeneric, game_version))
            .cast::<i32>();
        let raw = field.read_volatile();
        UnmapViewOfFile(view);
        raw
    });
    unsafe { CloseHandle(handle) };
    raw.and_then(game_version)
}

/// The build in `gameVersion`, or `None` if it doesn't look like one. 1.4200 reads 14200, so
/// anything under 1000 isn't a build: unwritten (0), or another field read through a layout that
/// changed in a newer game (the events before it hold small codes). A sanity floor, not a
/// documented range.
fn game_version(raw: i32) -> Option<i64> {
    (raw >= 1000).then_some(i64::from(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plausible_build_is_read() {
        assert_eq!(game_version(14200), Some(14200));
        // Not written yet, or an event code read through a changed layout
        for raw in [0, -1, 10, 999] {
            assert_eq!(game_version(raw), None, "{raw}");
        }
    }

    #[test]
    fn game_version_follows_the_events() {
        assert_eq!(offset_of!(SharedMemoryGeneric, game_version), 64);
    }
}
