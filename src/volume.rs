//! Read-only access to a mounted volume (`E:`) below its file system, for
//! what a directory listing cannot show: deleted files.
//!
//! The volume is opened for reading only, never locked, dismounted or
//! written. A worn card with unreadable spots is read around them: such a
//! spot reads as zeros and is counted, so a caller can say so.

use std::io::{self, Read, Seek, SeekFrom};

/// Device reads are whole pieces at piece offsets (a volume handle accepts
/// only whole sectors): a short one after a jump, long ones while reading on.
const JUMP_BLOCK: u64 = 64 * 1024;
const BLOCK: u64 = 1024 * 1024;
/// After a failed block, the piece one unreadable spot costs.
const PIECE: usize = 4096;

/// `Read + Seek` at any offset over a device that reads whole sectors.
pub struct BlockReader<R> {
    device: R,
    len: u64,
    pos: u64,
    block: Vec<u8>,
    block_start: u64,
    /// Unreadable parts of `block`, zeroed there.
    worn: Vec<std::ops::Range<usize>>,
    unreadable: u64,
}

impl<R: Read + Seek> BlockReader<R> {
    /// `len` is the size of the device, a multiple of its sector size.
    pub fn new(device: R, len: u64) -> Self {
        Self {
            device,
            len,
            pos: 0,
            block: Vec::new(),
            block_start: 0,
            worn: Vec::new(),
            unreadable: 0,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes handed out as zeros because the device could not read them. A
    /// spot handed out twice counts twice, so the difference around a copy
    /// is what that copy contains.
    pub fn unreadable_bytes(&self) -> u64 {
        self.unreadable
    }

    fn load(&mut self) -> io::Result<()> {
        let reading_on = !self.block.is_empty() && self.pos == self.block_end();
        let start = self.pos / JUMP_BLOCK * JUMP_BLOCK;
        let block = if reading_on { BLOCK } else { JUMP_BLOCK };
        let size = block.min(self.len - start) as usize;
        self.worn.clear();
        self.block.clear();
        let mut data = vec![0u8; size];
        if read_at(&mut self.device, start, &mut data).is_err() {
            for (i, piece) in data.chunks_mut(PIECE).enumerate() {
                let at = i * PIECE;
                if read_at(&mut self.device, start + at as u64, piece).is_err() {
                    piece.fill(0);
                    self.worn.push(at..at + piece.len());
                }
            }
            // Nothing at all: the card is gone, not worn.
            if self.worn.iter().map(|part| part.len()).sum::<usize>() == size {
                self.worn.clear();
                return Err(io::Error::other(format!(
                    "{start} 위치부터 {size}바이트를 전혀 읽지 못했습니다 — 매체가 빠졌거나 고장입니다"
                )));
            }
        }
        self.block = data;
        self.block_start = start;
        Ok(())
    }

    fn block_end(&self) -> u64 {
        self.block_start + self.block.len() as u64
    }
}

fn read_at(device: &mut (impl Read + Seek), start: u64, buf: &mut [u8]) -> io::Result<()> {
    device.seek(SeekFrom::Start(start))?;
    device.read_exact(buf)
}

impl<R: Read + Seek> Read for BlockReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        if !(self.block_start..self.block_end()).contains(&self.pos) {
            self.load()?;
        }
        let from = (self.pos - self.block_start) as usize;
        let to = self.block.len().min(from + buf.len());
        buf[..to - from].copy_from_slice(&self.block[from..to]);
        for part in &self.worn {
            self.unreadable += part.end.min(to).saturating_sub(part.start.max(from)) as u64;
        }
        self.pos += (to - from) as u64;
        Ok(to - from)
    }
}

impl<R: Read + Seek> Seek for BlockReader<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(by) => self.len.checked_add_signed(by),
            SeekFrom::Current(by) => self.pos.checked_add_signed(by),
        };
        self.pos = target.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(self.pos)
    }
}

/// A memory card Windows sees but gives no drive letter: it is offline (a
/// policy that protects evidence media) or letters are not assigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnmountedCard {
    /// Windows' disk number.
    pub disk: u32,
    pub total_bytes: u64,
    pub offline: bool,
    pub read_only: bool,
}

/// The unmounted cards. Only asks Windows about its disks: nothing on a
/// card is read, and no disk is opened for reading or writing.
#[cfg(windows)]
pub fn unmounted_cards() -> Vec<UnmountedCard> {
    const STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
    const STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    const DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
    const DISK_GET_DISK_ATTRIBUTES: u32 = 0x0007_00F0;
    const FILE_DEVICE_DISK: u32 = 7;
    const BUS_SD: u32 = 12;
    const BUS_MMC: u32 = 13;
    const MAX_DISKS: u32 = 64;

    let ask = |name: &str, code: u32, input: &[u8], answer: usize| -> Option<Vec<u8>> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        let device = std::fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(3)
            .open(name)
            .ok()?;
        let mut out = vec![0u8; 1024];
        let mut got = 0u32;
        unsafe {
            windows::Win32::System::IO::DeviceIoControl(
                windows::Win32::Foundation::HANDLE(device.as_raw_handle()),
                code,
                (!input.is_empty()).then_some(input.as_ptr().cast()),
                input.len() as u32,
                Some(out.as_mut_ptr().cast()),
                out.len() as u32,
                Some(&mut got),
                None,
            )
        }
        .ok()?;
        (got as usize >= answer).then_some(out)
    };
    let number = |bytes: &[u8], at: usize| {
        u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
    };
    // Local disks only: a network drive that is gone would hold this up.
    let mounted: Vec<u32> = ('A'..='Z')
        .filter(|letter| is_local_disk(*letter))
        .filter_map(|letter| {
            let answer = ask(
                &format!(r"\\.\{letter}:"),
                STORAGE_GET_DEVICE_NUMBER,
                &[],
                12,
            )?;
            (number(&answer, 0) == FILE_DEVICE_DISK).then(|| number(&answer, 4))
        })
        .collect();
    (0..MAX_DISKS)
        .filter(|disk| !mounted.contains(disk))
        .filter_map(|disk| {
            let name = format!(r"\\.\PhysicalDrive{disk}");
            let device = ask(&name, STORAGE_QUERY_PROPERTY, &[0; 12], 32)?;
            let removable = device[10] != 0 || [BUS_SD, BUS_MMC].contains(&number(&device, 28));
            if !removable {
                return None;
            }
            // Fails for the empty slot of a reader.
            let geometry = ask(&name, DISK_GET_DRIVE_GEOMETRY_EX, &[], 32)?;
            let total_bytes = u64::from_le_bytes(geometry[24..32].try_into().expect("8 bytes"));
            let attributes =
                ask(&name, DISK_GET_DISK_ATTRIBUTES, &[], 16).map_or(0, |a| number(&a, 8));
            (total_bytes > 0).then_some(UnmountedCard {
                disk,
                total_bytes,
                offline: attributes & 1 != 0,
                read_only: attributes & 2 != 0,
            })
        })
        .collect()
}

#[cfg(not(windows))]
pub fn unmounted_cards() -> Vec<UnmountedCard> {
    Vec::new()
}

/// Whether `letter` is a removable drive (a memory card, a USB stick).
#[cfg(windows)]
pub fn is_removable(letter: char) -> bool {
    drive_type(letter) == DRIVE_REMOVABLE
}

#[cfg(windows)]
const DRIVE_REMOVABLE: u32 = 2;

/// Whether `letter` is a disk of this computer, not a network or CD drive.
#[cfg(windows)]
fn is_local_disk(letter: char) -> bool {
    const DRIVE_FIXED: u32 = 3;
    [DRIVE_REMOVABLE, DRIVE_FIXED].contains(&drive_type(letter))
}

/// `GetDriveTypeW`; 0 (unknown) for anything but a letter.
#[cfg(windows)]
fn drive_type(letter: char) -> u32 {
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    if !letter.is_ascii_alphabetic() {
        return 0;
    }
    let root = wide(&format!("{letter}:\\"));
    unsafe { GetDriveTypeW(windows::core::PCWSTR(root.as_ptr())) }
}

/// What Windows says about a mounted volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub label: String,
    pub serial: u32,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

/// Fails for an empty slot of a card reader and for an unformatted card.
#[cfg(windows)]
pub fn info(letter: char) -> io::Result<VolumeInfo> {
    use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeInformationW};
    use windows::core::PCWSTR;
    let root = wide(&format!("{letter}:\\"));
    let root = PCWSTR(root.as_ptr());
    let mut name = [0u16; 261];
    let (mut serial, mut total_bytes, mut free_bytes) = (0u32, 0u64, 0u64);
    unsafe {
        GetVolumeInformationW(root, Some(&mut name), Some(&mut serial), None, None, None).and_then(
            |()| GetDiskFreeSpaceExW(root, None, Some(&mut total_bytes), Some(&mut free_bytes)),
        )
    }
    .map_err(os_error)?;
    let end = name.iter().position(|&unit| unit == 0).unwrap_or(0);
    Ok(VolumeInfo {
        label: String::from_utf16_lossy(&name[..end]),
        serial,
        total_bytes,
        free_bytes,
    })
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Opens the volume with drive letter `letter` for reading. Without
/// administrator rights Windows may answer `PermissionDenied`; see
/// [`open_volume_as_admin`].
#[cfg(windows)]
pub fn open_volume(letter: char) -> io::Result<BlockReader<std::fs::File>> {
    reader_of(open_device(letter)?)
}

#[cfg(windows)]
fn open_device(letter: char) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_SHARE_READ_WRITE: u32 = 0x3;
    if !letter.is_ascii_alphabetic() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_WRITE)
        .open(format!(r"\\.\{letter}:"))
}

#[cfg(windows)]
fn reader_of(device: std::fs::File) -> io::Result<BlockReader<std::fs::File>> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::IO::DeviceIoControl;
    /// Answers `GET_LENGTH_INFORMATION`: one 64-bit length.
    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;
    let mut len = 0i64;
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            HANDLE(device.as_raw_handle()),
            IOCTL_DISK_GET_LENGTH_INFO,
            None,
            0,
            Some((&raw mut len).cast()),
            size_of::<i64>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(os_error)?;
    let len = u64::try_from(len).map_err(io::Error::other)?;
    Ok(BlockReader::new(device, len))
}

#[cfg(windows)]
fn os_error(err: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(err.code().0 & 0xFFFF)
}

/// The CLI command [`open_volume_as_admin`] starts with administrator
/// rights: `open-volume <letter> <pid> <process start>`, which ends in [`hand_over`].
pub const HAND_OVER_COMMAND: &str = "open-volume";

/// [`open_volume`] through Windows' administrator prompt. Only a helper gets
/// the rights: it opens the volume read-only, hands the open volume to this
/// process and ends; everything read from the card is parsed without them.
/// A declined prompt is `ErrorKind::Interrupted`.
#[cfg(windows)]
pub fn open_volume_as_admin(letter: char) -> io::Result<BlockReader<std::fs::File>> {
    use std::os::windows::io::FromRawHandle as _;
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{PCWSTR, w};

    let exe = wide(&std::env::current_exe()?.to_string_lossy());
    let args = wide(&format!(
        "{HAND_OVER_COMMAND} {letter} {} {}",
        std::process::id(),
        started_at(unsafe { windows::Win32::System::Threading::GetCurrentProcess() })?
    ));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|err| {
        if err.code() == ERROR_CANCELLED.to_hresult() {
            io::Error::new(io::ErrorKind::Interrupted, "관리자 승인을 받지 못했습니다")
        } else {
            os_error(err)
        }
    })?;
    let mut code = 0u32;
    let ended = unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        let ended = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        ended
    };
    ended.map_err(os_error)?;
    let handle = decode_hand_over(code)?;
    reader_of(unsafe { std::fs::File::from_raw_handle(handle as *mut _) })
}

/// The helper's exit code: an even number is the handle it left in the
/// process it works for (handles are multiples of 4, in 32 bits), an odd one
/// carries a Windows error.
#[cfg(any(windows, test))]
fn decode_hand_over(code: u32) -> io::Result<usize> {
    match code {
        // 0xC…: an NTSTATUS, how Windows ends a crashed process.
        0 | 0xC000_0000.. => Err(io::Error::other(format!(
            "카드를 여는 과정이 끝까지 실행되지 않았습니다 (0x{code:X})"
        ))),
        code if code % 2 == 1 => Err(io::Error::from_raw_os_error((code >> 1) as i32)),
        handle => Ok(handle as usize),
    }
}

#[cfg(any(windows, test))]
fn encode_failure(err: &io::Error) -> u32 {
    const ERROR_GEN_FAILURE: i32 = 31;
    (err.raw_os_error().unwrap_or(ERROR_GEN_FAILURE) as u32) << 1 | 1
}

/// Body of `open-volume`: opens the removable drive `letter` for reading in
/// process `pid`, which must be the one that started at `started` and run
/// this same program. Returns the exit code for [`decode_hand_over`].
#[cfg(windows)]
pub fn hand_over(letter: char, pid: u32, started: u64) -> u32 {
    const ERROR_NOT_SUPPORTED: i32 = 50;
    let opened = if is_removable(letter) {
        open_device(letter)
    } else {
        Err(io::Error::from_raw_os_error(ERROR_NOT_SUPPORTED))
    };
    opened
        .and_then(|device| give_to_process(&device, pid, started))
        .unwrap_or_else(|err| encode_failure(&err))
}

#[cfg(windows)]
fn started_at(process: windows::Win32::Foundation::HANDLE) -> io::Result<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    unsafe { GetProcessTimes(process, created, exited, kernel, user) }.map_err(os_error)?;
    Ok(u64::from(times[0].dwHighDateTime) << 32 | u64::from(times[0].dwLowDateTime))
}

#[cfg(windows)]
fn give_to_process(device: &std::fs::File, pid: u32, started: u64) -> io::Result<u32> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED, HANDLE,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;

    let access = PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION;
    let target = unsafe { OpenProcess(access, false, pid) }.map_err(os_error)?;
    let mut name = vec![0u16; 32_768];
    let mut len = name.len() as u32;
    let mut handle = HANDLE::default();
    let result = unsafe {
        QueryFullProcessImageNameW(
            target,
            PROCESS_NAME_WIN32,
            PWSTR(name.as_mut_ptr()),
            &mut len,
        )
    }
    .map_err(os_error)
    .and_then(|()| {
        let asking = std::path::PathBuf::from(String::from_utf16_lossy(&name[..len as usize]));
        // The id may belong to a later process by the time it is approved.
        if started_at(target)? != started
            || asking.canonicalize()? != std::env::current_exe()?.canonicalize()?
        {
            return Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.0 as i32));
        }
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                HANDLE(device.as_raw_handle()),
                target,
                &mut handle,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .map_err(os_error)
    });
    let _ = unsafe { CloseHandle(target) };
    result.map(|()| handle.0 as usize as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::ops::Range;

    /// Refuses what a volume handle refuses and fails where the card is worn.
    struct Card {
        data: Cursor<Vec<u8>>,
        worn: Range<u64>,
    }
    impl Read for Card {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let pos = self.data.position();
            assert_eq!((pos % 512, buf.len() % 512), (0, 0), "whole sectors only");
            if pos < self.worn.end && self.worn.start < pos + buf.len() as u64 {
                return Err(io::Error::other("CRC"));
            }
            self.data.read(buf)
        }
    }
    impl Seek for Card {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.data.seek(to)
        }
    }

    fn card(len: usize, worn: Range<u64>) -> (Vec<u8>, BlockReader<Card>) {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
        let device = Card {
            data: Cursor::new(bytes.clone()),
            worn,
        };
        (bytes, BlockReader::new(device, len as u64))
    }

    #[test]
    fn any_offset_reads_through_whole_sector_reads() {
        let len = 2 * BLOCK as usize + 512;
        let (bytes, mut reader) = card(len, 0..0);
        for (at, n) in [(0, 3), (511, 2), (BLOCK as usize - 1, 700), (len - 5, 5)] {
            let mut buf = vec![0; n];
            reader.seek(SeekFrom::Start(at as u64)).unwrap();
            reader.read_exact(&mut buf).unwrap();
            assert_eq!(buf, bytes[at..at + n], "{n} bytes at {at}");
        }
        assert_eq!(reader.read(&mut [0; 8]).unwrap(), 0, "end of the card");
        assert_eq!(reader.unreadable_bytes(), 0);
    }

    #[test]
    fn a_worn_spot_is_zeroed_and_counted_and_the_rest_survives() {
        let (mut bytes, mut reader) = card(BLOCK as usize, 10_000..10_001);
        let mut all = Vec::new();
        reader.read_to_end(&mut all).unwrap();
        bytes[8192..12_288].fill(0);
        assert!(all == bytes, "only the 4 KiB around the spot are lost");
        assert_eq!(reader.unreadable_bytes(), 4096);

        // Another file in the same, still loaded block holds the spot too.
        reader.seek(SeekFrom::Start(9_000)).unwrap();
        reader.read_exact(&mut [0; 512]).unwrap();
        reader.seek(SeekFrom::Start(9_000)).unwrap();
        reader.read_exact(&mut [0; 512]).unwrap();
        assert_eq!(reader.unreadable_bytes(), 4096 + 2 * 512);
    }

    #[test]
    fn a_card_that_is_gone_is_an_error_not_zeros() {
        let (_, mut reader) = card(BLOCK as usize, 0..BLOCK);
        assert!(reader.read(&mut [0; 16]).is_err());
    }

    #[test]
    fn the_helper_answers_with_a_handle_or_the_reason() {
        assert_eq!(decode_hand_over(0x1a4).unwrap(), 0x1a4);
        for crashed in [0, 0xC000_0005, 0xC000_013A] {
            assert!(decode_hand_over(crashed).is_err(), "{crashed:X}");
        }
        let denied = io::Error::from_raw_os_error(5);
        let answer = decode_hand_over(encode_failure(&denied)).unwrap_err();
        assert_eq!(answer.raw_os_error(), Some(5));
        assert!(decode_hand_over(encode_failure(&io::Error::other("x"))).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_handed_over_file_stays_readable_after_the_giver_closed_it() {
        use std::os::windows::io::FromRawHandle as _;
        let path = std::env::temp_dir().join(format!("ft-hand-over-{}", std::process::id()));
        std::fs::write(&path, b"card").unwrap();
        let device = std::fs::File::open(&path).unwrap();
        let me = unsafe { windows::Win32::System::Threading::GetCurrentProcess() };
        let started = started_at(me).unwrap();
        assert!(give_to_process(&device, std::process::id(), started + 1).is_err());
        let code = give_to_process(&device, std::process::id(), started).unwrap();
        drop(device);
        let handle = decode_hand_over(code).unwrap();
        let mut given = unsafe { std::fs::File::from_raw_handle(handle as *mut _) };
        let mut text = String::new();
        given.read_to_string(&mut text).unwrap();
        assert_eq!(text, "card");
        drop(given);
        let _ = std::fs::remove_file(path);
    }

    #[cfg(windows)]
    #[test]
    fn only_removable_drives_are_handed_over_and_only_to_this_program() {
        assert!(decode_hand_over(hand_over('C', std::process::id(), 0)).is_err());
        let mut other = std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let started = {
            use std::os::windows::io::AsRawHandle as _;
            started_at(windows::Win32::Foundation::HANDLE(other.as_raw_handle())).unwrap()
        };
        let refused = give_to_process(&file, other.id(), started).unwrap_err();
        let _ = other.kill();
        let _ = other.wait();
        assert_eq!(refused.raw_os_error(), Some(5));
    }
}
