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
/// holds no build. It's mapped read-only, copied and closed again: a few system calls that don't
/// wait on the game, so it can run on the game's thread. The build doesn't change while the game
/// runs, so it's read without the SDK's lock: a 32-bit value, aligned, so never half-written.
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
    let mut copy = [0u8; size_of::<SharedMemoryGeneric>()];
    let view = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, copy.len()) };
    let mapped = !view.Value.is_null();
    if mapped {
        unsafe {
            std::ptr::copy_nonoverlapping(view.Value.cast::<u8>(), copy.as_mut_ptr(), copy.len());
            UnmapViewOfFile(view);
        }
    }
    unsafe { CloseHandle(handle) };
    mapped.then(|| game_version(&copy)).flatten()
}

/// The build in the start of the mapping: `None` if it's too short, or holds no build (≤ 0).
fn game_version(bytes: &[u8]) -> Option<i64> {
    let offset = offset_of!(SharedMemoryGeneric, game_version);
    let field = bytes.get(offset..offset + size_of::<i32>())?;
    let version = i32::from_le_bytes(field.try_into().ok()?);
    (version > 0).then_some(i64::from(version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_game_version_from_the_generic_block() {
        let mut block = vec![0u8; size_of::<SharedMemoryGeneric>()];
        let offset = offset_of!(SharedMemoryGeneric, game_version);
        block[offset..offset + 4].copy_from_slice(&14200i32.to_le_bytes());
        assert_eq!(game_version(&block), Some(14200));
        assert_eq!(game_version(&[]), None);
        assert_eq!(game_version(&block[..offset + 3]), None);

        // Not written yet, or not a build
        for version in [0i32, -1] {
            block[offset..offset + 4].copy_from_slice(&version.to_le_bytes());
            assert_eq!(game_version(&block), None, "{version}");
        }
    }
}
