// SPDX-License-Identifier: BSD-2-Clause

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use std::sync::Mutex;

use drm_fourcc::format;

use crate::display::{Host, Layout, Memory, Scanout};
use crate::proto::{self, Command, Rect};

#[derive(Default)]
struct Log {
    sent: Mutex<Vec<(Command, Vec<u8>)>>,
    /// What the device has not let go of.
    held: Mutex<Vec<Arc<dyn Any + Send + Sync>>>,
}

impl Host for Log {
    fn send(
        &self,
        cmd: Command,
        backing: Vec<u8>,
        keep: Option<Arc<dyn Any + Send + Sync>>,
    ) -> bool {
        self.sent.lock().unwrap().push((cmd, backing));
        self.held.lock().unwrap().extend(keep);
        true
    }
}

impl Log {
    fn take(&self) -> Vec<Command> {
        self.sent.lock().unwrap().drain(..).map(|c| c.0).collect()
    }
}

struct Fb;

const LAYOUT: Layout = Layout {
    format: format::XRGB8888,
    height: 600,
    // 800 pixels wide, padded to 832.
    pitch: 3328,
    offset: 4096,
};

const SCREEN: Rect = Rect {
    x: 0,
    y: 0,
    w: 800,
    h: 600,
};

fn memory(keep: &Arc<u32>) -> impl FnOnce() -> Option<Memory> {
    let keep: Arc<dyn Any + Send + Sync> = keep.clone();
    move || {
        Some(Memory {
            pages: vec![0x1000, 0x2000, 0x9000],
            keep,
        })
    }
}

#[test]
fn a_framebuffer_is_made_into_a_resource_once() {
    let host = Log::default();
    let mut s = Scanout::new(0);
    let (fb, buf) = (Arc::new(Fb), Arc::new(0u32));
    assert!(s.show(&host, &fb, LAYOUT, SCREEN, memory(&buf)));
    let sent = host.take();
    assert_eq!(
        sent,
        [
            // The resource is as wide as the pitch.
            Command::Create2d {
                resource: 1,
                format: 2,
                width: 832,
                height: 600,
            },
            // Two pages next to each other are one range.
            Command::AttachBacking {
                resource: 1,
                entries: 2,
            },
            Command::TransferToHost {
                resource: 1,
                rect: SCREEN,
                offset: 4096,
            },
            Command::SetScanout {
                scanout: 0,
                resource: 1,
                rect: SCREEN,
            },
            Command::Flush {
                resource: 1,
                rect: SCREEN,
            },
        ]
    );
    // Its pixels changed: they are copied and flushed again, no more.
    assert!(s.show(&host, &fb, LAYOUT, SCREEN, || panic!("asked again")));
    assert!(matches!(
        host.take()[..],
        [Command::TransferToHost { .. }, Command::Flush { .. }]
    ));
}

#[test]
fn a_gone_framebuffer_is_freed_once_something_else_shows() {
    let host = Log::default();
    let mut s = Scanout::new(0);
    let (first, a) = (Arc::new(Fb), Arc::new(0u32));
    let (second, b) = (Arc::new(Fb), Arc::new(1u32));
    assert!(s.show(&host, &first, LAYOUT, SCREEN, memory(&a)));
    drop(first);
    host.take();
    host.held.lock().unwrap().clear();
    assert!(s.show(&host, &second, LAYOUT, SCREEN, memory(&b)));
    let sent = host.take();
    let at = |c: &Command| sent.iter().position(|x| x == c).unwrap();
    // The new one is on screen before the old one goes.
    assert!(
        at(&Command::SetScanout {
            scanout: 0,
            resource: 2,
            rect: SCREEN
        }) < at(&Command::DetachBacking { resource: 1 })
    );
    assert!(at(&Command::DetachBacking { resource: 1 }) < at(&Command::Unref { resource: 1 }));
    // Its pages are held until the device answers the last command.
    assert!(Arc::strong_count(&a) > 1);
}

#[test]
fn the_resource_on_screen_is_kept_until_the_scanout_is_off() {
    let host = Log::default();
    let mut s = Scanout::new(1);
    let (fb, buf) = (Arc::new(Fb), Arc::new(0u32));
    assert!(s.show(&host, &fb, LAYOUT, SCREEN, memory(&buf)));
    drop(fb);
    host.take();
    s.hide(&host);
    assert_eq!(
        host.take(),
        [
            Command::SetScanout {
                scanout: 1,
                resource: 0,
                rect: Rect::default(),
            },
            Command::DetachBacking { resource: 1 },
            Command::Unref { resource: 1 },
        ]
    );
}

#[test]
fn what_does_not_fit_is_refused() {
    let host = Log::default();
    let mut s = Scanout::new(0);
    let (fb, buf) = (Arc::new(Fb), Arc::new(0u32));
    let wide = Rect { w: 833, ..SCREEN };
    assert!(!s.show(&host, &fb, LAYOUT, wide, memory(&buf)));
    let odd = Layout {
        pitch: 3330,
        ..LAYOUT
    };
    assert!(!s.show(&host, &fb, odd, SCREEN, memory(&buf)));
    assert!(host.take().is_empty());
}

#[test]
fn commands_are_encoded_as_the_specification_lays_them_out() {
    let words = |b: &[u8]| -> Vec<u32> {
        b.chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    };
    let b = Command::TransferToHost {
        resource: 7,
        rect: Rect {
            x: 1,
            y: 2,
            w: 3,
            h: 4,
        },
        offset: 0x1_0000_0008,
    }
    .encode();
    assert_eq!(b.len(), proto::HEADER + 32);
    assert_eq!(words(&b), [0x105, 0, 0, 0, 0, 0, 1, 2, 3, 4, 8, 1, 7, 0]);
    let b = Command::SetScanout {
        scanout: 1,
        resource: 7,
        rect: SCREEN,
    }
    .encode();
    assert_eq!(words(&b[proto::HEADER..]), [0, 0, 800, 600, 1, 7]);
}

#[test]
fn the_3d_commands_are_encoded_as_the_specification_lays_them_out() {
    let words = |b: &[u8]| -> Vec<u32> {
        b.chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    };
    let b = Command::GetCapsetInfo { index: 2 }.encode();
    assert_eq!(words(&b), [0x108, 0, 0, 0, 0, 0, 2, 0]);
    // The context is in the header; the capability set is the low byte of
    // `context_init`; the name is 64 bytes.
    let b = Command::CreateContext { ctx: 5, capset: 4 }.encode();
    assert_eq!(b.len(), proto::HEADER + 8 + 64);
    assert_eq!(words(&b[..proto::HEADER]), [0x200, 0, 0, 0, 5, 0]);
    assert_eq!(words(&b[proto::HEADER..proto::HEADER + 8]), [0, 4]);
    let b = Command::DestroyContext { ctx: 5 }.encode();
    assert_eq!(words(&b), [0x201, 0, 0, 0, 5, 0]);
    // The cursor queue's: position, resource, hot spot; negative positions
    // are the same bits.
    let b = Command::UpdateCursor {
        scanout: 0,
        x: -1,
        y: 7,
        resource: 9,
        hot_x: 3,
        hot_y: 4,
    }
    .encode();
    assert_eq!(
        words(&b),
        [0x300, 0, 0, 0, 0, 0, 0, u32::MAX, 7, 0, 9, 3, 4, 0]
    );
    let b = Command::MoveCursor {
        scanout: 0,
        x: 5,
        y: 6,
    }
    .encode();
    assert_eq!(words(&b[proto::HEADER..]), [0, 5, 6, 0, 0, 0, 0, 0]);
    // A capability set's description.
    let mut a = vec![0u8; proto::HEADER + 16];
    a[..4].copy_from_slice(&0x1102u32.to_le_bytes());
    a[proto::HEADER..proto::HEADER + 12].copy_from_slice(&[4, 0, 0, 0, 1, 0, 0, 0, 160, 0, 0, 0]);
    assert_eq!(proto::capset_info(&a), Some((4, 1, 160)));
    assert_eq!(proto::capset_name(4), "venus");
    assert_eq!(proto::capset_info(&a[..proto::HEADER]), None);
}

#[test]
fn display_info_lists_the_enabled_scanouts() {
    let mut b = vec![0u8; proto::DISPLAY_INFO];
    let mut put = |at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put(0, proto::RESP_OK_DISPLAY_INFO);
    let second = proto::HEADER + 24;
    put(second + 8, 1280);
    put(second + 12, 800);
    put(second + 16, 1);
    assert_eq!(proto::display_info(&b), [(1, 1280, 800)]);
    assert!(proto::display_info(&b[..proto::HEADER]).is_empty());
}

#[test]
fn the_host_visible_region_is_first_fit_and_coalesces() {
    let r = crate::region::Region::new(0x10_0000_0000, 16 * 4096);
    let a = r.alloc(4096).unwrap();
    let b = r.alloc(5000).unwrap();
    let c = r.alloc(4096).unwrap();
    assert_eq!((a, b, c), (0, 4096, 12288));
    assert_eq!(r.phys(b), 0x10_0000_1000);
    // A hole is filled before the end is used.
    r.release(a, 4096);
    assert_eq!(r.alloc(4096), Some(0));
    r.release(0, 4096);
    r.release(c, 4096);
    r.release(b, 5000);
    assert_eq!(r.free_bytes(), 16 * 4096);
    // Everything coalesced: the whole region is one range again.
    assert_eq!(r.alloc(16 * 4096), Some(0));
    assert_eq!(r.alloc(1), None);
    assert_eq!(r.alloc(0), None);
}
