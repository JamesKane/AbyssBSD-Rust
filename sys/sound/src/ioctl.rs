// SPDX-License-Identifier: BSD-2-Clause
//! The requests `/dev/dsp` and `/dev/mixer` take: the `SNDCTL_DSP_*`, `SOUND_PCM_*`,
//! `SOUND_MIXER_*`, and `SNDCTL_*INFO` families, with the results FreeBSD 15.1 gave
//! (tests/corpus/freebsd/sound/soundreq-*.txt).
//!
//! A request's argument is the bytes the kernel copied in; the reply is written back into them.
//! Requests that wait (`SNDCTL_DSP_SYNC`) are the caller's: [`Outcome::Sync`] says so.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::mem::offset_of;
use sync::SpinLock;

use abi::errno::Errno;
use abi::soundcard as sc;
use pcm::format::SampleFormat;

use crate::dsp::{Chan, Dir, Dsp, VPC_0DB};
use crate::mixer::Level;
use crate::pcm::{MAX_BUFFER, Pcm};
use crate::registry;

/// What a request asks the caller to do after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// `SNDCTL_DSP_SYNC`: wait for the playback channel to drain, then call [`Dsp::sync_done`].
    Sync,
}

/// What the request is a request of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node {
    Dsp,
    Mixer,
}

fn geti(arg: &[u8], off: usize) -> i32 {
    arg.get(off..off + 4)
        .and_then(|b| b.try_into().ok())
        .map_or(0, i32::from_ne_bytes)
}

fn puti(arg: &mut [u8], off: usize, v: i32) {
    if let Some(b) = arg.get_mut(off..off + 4) {
        b.copy_from_slice(&v.to_ne_bytes());
    }
}

fn puts(arg: &mut [u8], off: usize, cap: usize, s: &str) {
    if let Some(b) = arg.get_mut(off..off + cap) {
        b.fill(0);
        let n = s.len().min(cap.saturating_sub(1));
        b[..n].copy_from_slice(&s.as_bytes()[..n]);
    }
}

fn nr(req: u32) -> u32 {
    req & 0xff
}

fn group(req: u32) -> u8 {
    ((req >> 8) & 0xff) as u8
}

/// The request's direction bits (`IOC_VOID`, `IOC_OUT`, `IOC_IN`).
fn dir(req: u32) -> u32 {
    req & 0xe000_0000
}

fn set_pcm_gain(pcm: &Pcm) {
    pcm.refresh_gain();
}

/// `/dev/mixer` requests on `pcm`.
fn mixer(pcm: &Arc<Pcm>, req: u32, arg: &mut [u8]) -> Result<(), Errno> {
    let n = nr(req) as usize;
    let out = dir(req) & 0x4000_0000 != 0;
    let inp = dir(req) & 0x8000_0000 != 0;
    if req == sc::SOUND_MIXER_INFO {
        // Only the mixer node answers it.
        return Err(Errno::EINVAL);
    }
    let mut m = pcm.mixer.lock();
    let v = geti(arg, 0) as u32;
    let r: Result<u32, Errno> = match n as u32 {
        sc::SOUND_MIXER_DEVMASK if out && !inp => Ok(m.devmask()),
        sc::SOUND_MIXER_RECMASK if out && !inp => Ok(m.recmask()),
        sc::SOUND_MIXER_STEREODEVS if out && !inp => Ok(m.stereodevs()),
        sc::SOUND_MIXER_CAPS if out && !inp => Ok(m.caps()),
        sc::SOUND_MIXER_RECSRC if inp => Ok(m.set_recsrc(v)),
        sc::SOUND_MIXER_RECSRC => Ok(m.recsrc()),
        sc::SOUND_MIXER_MUTE if inp => Ok(m.set_mute(v)),
        sc::SOUND_MIXER_MUTE => Ok(m.mute()),
        sc::SOUND_MIXER_ENHANCE | sc::SOUND_MIXER_LOUD => Err(Errno::ENXIO),
        d if d < sc::SOUND_MIXER_NRDEVICES => {
            if inp {
                m.set(n, Level::decode(v)).map(Level::encode)
            } else {
                m.get(n).map(Level::encode)
            }
        }
        _ => Err(Errno::ENXIO),
    };
    // What the driver is told, read while the lock is held.
    let told = if inp && r.is_ok() {
        Some((m.get(n).ok(), m.mute(), m.recsrc()))
    } else {
        None
    };
    drop(m);
    if n as u32 == sc::SOUND_MIXER_PCM || n as u32 == sc::SOUND_MIXER_MUTE {
        set_pcm_gain(pcm);
    }
    if let (Some((level, mute, recsrc)), Some(hook)) = (told, pcm.mixer_hook()) {
        match n as u32 {
            sc::SOUND_MIXER_MUTE => hook.mute(mute),
            sc::SOUND_MIXER_RECSRC => hook.recsrc(recsrc),
            d if d < sc::SOUND_MIXER_NRDEVICES => {
                if let Some(l) = level {
                    hook.level(n, l.left, l.right);
                }
            }
            _ => {}
        }
    }
    let v = r?;
    // A write gives back what it was given (FreeBSD's `mixer_ioctl_cmd` leaves the argument);
    // only a read fills it.
    if !inp {
        puti(arg, 0, v as i32);
    }
    Ok(())
}

fn audioinfo(pcm: &Pcm, arg: &mut [u8], engine: bool) {
    let cfg = pcm.config();
    let u = cfg.unit as i32;
    let o = |f: usize| f;
    puti(
        arg,
        o(offset_of!(sc::OssAudioinfo, dev)),
        if engine { u + 1 } else { u },
    );
    let name = if engine {
        alloc::format!("dsp{}.virtual_play.0", cfg.unit)
    } else {
        cfg.desc.clone()
    };
    puts(arg, offset_of!(sc::OssAudioinfo, name), 64, &name);
    let caps = if engine {
        sc::PCM_CAP_OUTPUT
            | sc::PCM_CAP_VIRTUAL
            | sc::PCM_CAP_TRIGGER
            | sc::PCM_CAP_MMAP
            | sc::PCM_CAP_REALTIME
    } else {
        sc::PCM_CAP_OUTPUT
            | sc::PCM_CAP_INPUT
            | sc::PCM_CAP_VIRTUAL
            | sc::PCM_CAP_TRIGGER
            | sc::PCM_CAP_MMAP
            | sc::PCM_CAP_REALTIME
    };
    puti(arg, offset_of!(sc::OssAudioinfo, caps), caps as i32);
    let f = cfg.mix_format.sample.afmt() as i32;
    puti(arg, offset_of!(sc::OssAudioinfo, iformats), f);
    puti(arg, offset_of!(sc::OssAudioinfo, oformats), f);
    puti(arg, offset_of!(sc::OssAudioinfo, card_number), u);
    puti(arg, offset_of!(sc::OssAudioinfo, port_number), 0);
    puti(arg, offset_of!(sc::OssAudioinfo, mixer_dev), u);
    puti(arg, offset_of!(sc::OssAudioinfo, enabled), 1);
    puti(
        arg,
        offset_of!(sc::OssAudioinfo, min_rate),
        cfg.hw.min_rate as i32,
    );
    puti(
        arg,
        offset_of!(sc::OssAudioinfo, max_rate),
        cfg.hw.max_rate as i32,
    );
    puti(
        arg,
        offset_of!(sc::OssAudioinfo, min_channels),
        i32::from(cfg.hw.min_channels),
    );
    puti(
        arg,
        offset_of!(sc::OssAudioinfo, max_channels),
        i32::from(cfg.hw.max_channels),
    );
    puti(arg, offset_of!(sc::OssAudioinfo, latency), -1);
    puts(
        arg,
        offset_of!(sc::OssAudioinfo, devnode),
        32,
        &alloc::format!("/dev/dsp{}", cfg.unit),
    );
}

/// Requests both nodes answer: the `SNDCTL_*INFO` family and the version.
fn info(node: Node, req: u32, arg: &mut [u8]) -> Option<Result<(), Errno>> {
    let devs = registry::all();
    let cur = registry::unit(u32::try_from(registry::default_unit()).unwrap_or(0));
    Some(match req {
        sc::OSS_GETVERSION => {
            puti(arg, 0, 0x40000);
            Ok(())
        }
        sc::SNDCTL_SYSINFO => {
            puts(
                arg,
                offset_of!(sc::OssSysinfo, product),
                32,
                "FreeBSD native OSS ABI",
            );
            puts(arg, offset_of!(sc::OssSysinfo, version), 32, "1501000");
            puti(arg, offset_of!(sc::OssSysinfo, versionnum), 0x40000);
            puti(
                arg,
                offset_of!(sc::OssSysinfo, numaudios),
                devs.len() as i32,
            );
            puti(
                arg,
                offset_of!(sc::OssSysinfo, nummixers),
                devs.len() as i32,
            );
            puti(arg, offset_of!(sc::OssSysinfo, numcards), devs.len() as i32);
            puti(
                arg,
                offset_of!(sc::OssSysinfo, numaudioengines),
                devs.iter()
                    .map(|p| 2 + p.channels().iter().map(|d| d.directions()).sum::<usize>())
                    .sum::<usize>() as i32,
            );
            puts(arg, offset_of!(sc::OssSysinfo, license), 16, "BSD");
            Ok(())
        }
        sc::SNDCTL_AUDIOINFO | sc::SNDCTL_AUDIOINFO_EX | sc::SNDCTL_ENGINEINFO => {
            let want = geti(arg, offset_of!(sc::OssAudioinfo, dev));
            let target = if want == -1 {
                cur
            } else {
                u32::try_from(want).ok().and_then(registry::unit)
            };
            match target {
                Some(p) => {
                    audioinfo(&p, arg, req == sc::SNDCTL_ENGINEINFO);
                    Ok(())
                }
                None => Err(Errno::EINVAL),
            }
        }
        sc::SNDCTL_MIXERINFO if node == Node::Mixer => {
            let want = geti(arg, offset_of!(sc::OssMixerinfo, dev));
            let target = if want == -1 {
                cur
            } else {
                u32::try_from(want).ok().and_then(registry::unit)
            };
            match target {
                Some(p) => {
                    let u = p.config().unit as i32;
                    puti(arg, offset_of!(sc::OssMixerinfo, dev), u);
                    puts(
                        arg,
                        offset_of!(sc::OssMixerinfo, name),
                        32,
                        &alloc::format!("pcm{u}:mixer"),
                    );
                    puti(arg, offset_of!(sc::OssMixerinfo, enabled), 1);
                    puti(arg, offset_of!(sc::OssMixerinfo, card_number), u);
                    Ok(())
                }
                None => Err(Errno::EINVAL),
            }
        }
        sc::SNDCTL_MIXERINFO => Err(Errno::EINVAL),
        sc::SNDCTL_CARDINFO => {
            let card = geti(arg, offset_of!(sc::OssCardInfo, card));
            match u32::try_from(card).ok().and_then(registry::unit) {
                Some(p) => {
                    let c = p.config();
                    puts(
                        arg,
                        offset_of!(sc::OssCardInfo, shortname),
                        16,
                        &p.nameunit(),
                    );
                    puts(arg, offset_of!(sc::OssCardInfo, longname), 128, &c.desc);
                    puts(arg, offset_of!(sc::OssCardInfo, hw_info), 400, &c.status);
                    Ok(())
                }
                None => Err(Errno::ENXIO),
            }
        }
        _ => return None,
    })
}

/// `/dev/mixerN`.
///
/// # Errors
///
/// What FreeBSD answers.
pub fn mixer_node(pcm: &Arc<Pcm>, req: u32, arg: &mut [u8]) -> Result<(), Errno> {
    if req == sc::SOUND_MIXER_INFO {
        let u = pcm.config().unit;
        puts(
            arg,
            offset_of!(sc::MixerInfo, id),
            16,
            &alloc::format!("pcm{u}:mixer"),
        );
        puts(arg, offset_of!(sc::MixerInfo, name), 32, &pcm.config().desc);
        let c = pcm.mixer.lock().modify_counter;
        puti(arg, offset_of!(sc::MixerInfo, modify_counter), c as i32);
        return Ok(());
    }
    if let Some(r) = info(Node::Mixer, req, arg) {
        return r;
    }
    if group(req) == b'M' {
        return mixer(pcm, req, arg);
    }
    Err(Errno::EINVAL)
}

fn chan_mut(st: &mut crate::dsp::DspState, play: bool) -> Option<&mut Chan> {
    if play {
        st.play.as_mut()
    } else {
        st.rec.as_mut()
    }
}

fn log2_floor(v: usize) -> u32 {
    usize::BITS - 1 - v.max(1).leading_zeros()
}

/// Channels held until a group starts them together (`SNDCTL_DSP_SYNCGROUP`).
struct Group {
    id: i32,
    members: Vec<(Weak<Dsp>, u32)>,
}

static GROUPS: SpinLock<(i32, Vec<Group>)> = SpinLock::new((0, Vec::new()));

/// `SNDCTL_DSP_SYNCGROUP`: puts `d`'s channels of the `mode` asked into group `id`, a new one for
/// 0. The channels stay stopped until [`syncstart`].
fn syncgroup(d: &Arc<Dsp>, arg: &mut [u8]) -> Result<(), Errno> {
    let id = geti(arg, offset_of!(sc::OssSyncgroup, id));
    let mode = geti(arg, offset_of!(sc::OssSyncgroup, mode)) as u32;
    let mut g = GROUPS.lock();
    let id = if id == 0 {
        g.0 += 1;
        let n = g.0;
        g.1.push(Group {
            id: n,
            members: Vec::new(),
        });
        n
    } else {
        id
    };
    let group = g.1.iter_mut().find(|x| x.id == id).ok_or(Errno::EINVAL)?;
    group.members.retain(|(w, _)| w.strong_count() > 0);
    group.members.push((Arc::downgrade(d), mode));
    drop(g);
    let mut st = d.st.lock();
    if mode & sc::PCM_ENABLE_OUTPUT != 0
        && let Some(c) = st.play.as_mut()
    {
        c.user_trigger = true;
        c.running = false;
    }
    if mode & sc::PCM_ENABLE_INPUT != 0
        && let Some(c) = st.rec.as_mut()
    {
        c.user_trigger = true;
        c.running = false;
    }
    drop(st);
    puti(arg, offset_of!(sc::OssSyncgroup, id), id);
    Ok(())
}

/// `SNDCTL_DSP_SYNCSTART`: starts every channel of group `id` at once, and ends the group.
fn syncstart(id: i32) -> Result<(), Errno> {
    let members = {
        let mut g = GROUPS.lock();
        let at = g.1.iter().position(|x| x.id == id).ok_or(Errno::EINVAL)?;
        g.1.remove(at).members
    };
    for (w, mode) in members {
        let Some(d) = w.upgrade() else { continue };
        let mut st = d.st.lock();
        if mode & sc::PCM_ENABLE_OUTPUT != 0
            && let Some(c) = st.play.as_mut()
        {
            c.user_trigger = false;
            c.running = true;
            c.started = true;
        }
        if mode & sc::PCM_ENABLE_INPUT != 0
            && let Some(c) = st.rec.as_mut()
        {
            c.user_trigger = false;
            c.running = true;
            c.started = true;
        }
    }
    Ok(())
}

/// `/dev/dsp`: `d`'s request `req`.
///
/// # Errors
///
/// What FreeBSD answers.
#[allow(clippy::too_many_lines)]
pub fn dsp_node(d: &Arc<Dsp>, req: u32, arg: &mut [u8]) -> Result<Outcome, Errno> {
    let pcm = d.pcm();
    let cfg = pcm.config();
    if let Some(r) = info(Node::Dsp, req, arg) {
        return r.map(|()| Outcome::Done);
    }
    if group(req) == b'M' {
        return mixer(pcm, req, arg).map(|()| Outcome::Done);
    }
    match req {
        sc::SNDCTL_DSP_SYNCGROUP => return syncgroup(d, arg).map(|()| Outcome::Done),
        sc::SNDCTL_DSP_SYNCSTART => return syncstart(geti(arg, 0)).map(|()| Outcome::Done),
        _ => {}
    }
    let v = geti(arg, 0);
    let mut st = d.st.lock();
    let any_started =
        st.play.as_ref().is_some_and(|c| c.started) || st.rec.as_ref().is_some_and(|c| c.started);
    let mapped =
        st.play.as_ref().is_some_and(|c| c.mapped) || st.rec.as_ref().is_some_and(|c| c.mapped);
    let both = st.play.is_some() && st.rec.is_some();
    macro_rules! each {
        ($c:ident => $body:expr) => {{
            let s = &mut *st;
            for $c in [s.play.as_mut(), s.rec.as_mut()].into_iter().flatten() {
                $body
            }
        }};
    }
    match req {
        sc::SNDCTL_DSP_GETFMTS => {
            let all = SampleFormat::ALL.iter().fold(0u32, |a, f| a | f.afmt());
            puti(arg, 0, all as i32);
        }
        sc::SNDCTL_DSP_GETCAPS => {
            let mut caps =
                sc::PCM_CAP_REALTIME | sc::PCM_CAP_TRIGGER | sc::PCM_CAP_MMAP | sc::PCM_CAP_VIRTUAL;
            if both {
                caps |= sc::PCM_CAP_DUPLEX;
            }
            puti(arg, 0, caps as i32);
        }
        sc::SNDCTL_DSP_SETFMT | sc::SOUND_PCM_READ_BITS => {
            let c = st.play.as_ref().or(st.rec.as_ref()).ok_or(Errno::EINVAL)?;
            let cur = c.fmt.afmt() as i32;
            if req == sc::SOUND_PCM_READ_BITS {
                puti(arg, 0, c.fmt.bits() as i32);
            } else if v == 0 {
                puti(arg, 0, cur);
            } else {
                if any_started || mapped {
                    return Err(Errno::EINVAL);
                }
                let f = match SampleFormat::from_afmt(v as u32) {
                    Some(f) => f,
                    None if (v as u32).count_ones() == 1 => return Err(Errno::ENODEV),
                    None => return Err(Errno::EINVAL),
                };
                each!(c => {
                    c.fmt = f;
                    Dsp::rebuilt(c, cfg);
                    if !c.frag_set { let p = pcm.settings.lock().latency; c.set_policy(p); }
                });
                puti(arg, 0, f.afmt() as i32);
            }
        }
        sc::SNDCTL_DSP_SPEED | sc::SOUND_PCM_READ_RATE => {
            if req == sc::SOUND_PCM_READ_RATE {
                let c = st.play.as_ref().or(st.rec.as_ref()).ok_or(Errno::EINVAL)?;
                puti(arg, 0, c.rate as i32);
            } else {
                if v < 0 {
                    return Err(Errno::E2BIG);
                }
                if v == 0 {
                    return Err(Errno::EINVAL);
                }
                if any_started || mapped {
                    return Err(Errno::EINVAL);
                }
                let rate = (v as u32).clamp(cfg.hw.min_rate.max(1), cfg.hw.max_rate);
                each!(c => {
                    c.rate = rate;
                    Dsp::rebuilt(c, cfg);
                });
                puti(arg, 0, rate as i32);
            }
        }
        sc::SNDCTL_DSP_CHANNELS | sc::SOUND_PCM_READ_CHANNELS | sc::SNDCTL_DSP_STEREO => {
            let stereo = req == sc::SNDCTL_DSP_STEREO;
            if req == sc::SOUND_PCM_READ_CHANNELS || (!stereo && v == 0) {
                let c = st.play.as_ref().or(st.rec.as_ref()).ok_or(Errno::EINVAL)?;
                puti(arg, 0, i32::from(c.channels));
            } else {
                if v < 0 {
                    return Err(Errno::EINVAL);
                }
                if any_started || mapped {
                    return Err(Errno::EINVAL);
                }
                let n = if stereo {
                    if v > 0 { 2 } else { 1 }
                } else {
                    v.clamp(1, 8) as u8
                };
                each!(c => {
                    c.channels = n;
                    Dsp::rebuilt(c, cfg);
                    if !c.frag_set { let p = pcm.settings.lock().latency; c.set_policy(p); }
                });
                puti(
                    arg,
                    0,
                    if stereo {
                        i32::from(n) - 1
                    } else {
                        i32::from(n)
                    },
                );
            }
        }
        sc::SNDCTL_DSP_GETBLKSIZE => {
            let c = st.play.as_ref().or(st.rec.as_ref()).ok_or(Errno::EINVAL)?;
            puti(arg, 0, c.blksz as i32);
        }
        sc::SNDCTL_DSP_SETBLKSIZE => {
            if mapped {
                return Err(Errno::EINVAL);
            }
            each!(c => {
                let cnt = c.blkcnt;
                c.set_geometry(v.max(0) as usize, cnt);
                c.frag_set = true;
            });
        }
        sc::SNDCTL_DSP_SETFRAGMENT => {
            if st.play.is_none() && st.rec.is_none() {
                return Err(Errno::EINVAL);
            }
            if v != 0 {
                if mapped {
                    return Err(Errno::EINVAL);
                }
                let lg = ((v & 0xffff) as u32).clamp(4, 16);
                let cnt = (((v >> 16) & 0x7fff) as usize).clamp(2, 8192);
                let size = 1usize << lg;
                let cnt = cnt.min(MAX_BUFFER / size).max(2);
                each!(c => {
                    c.set_geometry(size, cnt);
                    c.frag_set = true;
                });
            }
            let c = st.play.as_ref().or(st.rec.as_ref()).ok_or(Errno::EINVAL)?;
            puti(
                arg,
                0,
                ((c.blkcnt as i32) << 16) | log2_floor(c.blksz) as i32,
            );
        }
        sc::SNDCTL_DSP_SUBDIVIDE => {
            let frag_set = st
                .play
                .as_ref()
                .or(st.rec.as_ref())
                .is_some_and(|c| c.frag_set);
            if frag_set || mapped || !matches!(v, 1 | 2 | 4 | 8 | 16) {
                return Err(Errno::EINVAL);
            }
            each!(c => {
                let (size, cnt) = (c.blksz / v as usize, c.blkcnt * v as usize);
                c.set_geometry(size, cnt);
            });
        }
        sc::SNDCTL_DSP_POLICY => {
            if !(0..=10).contains(&v) || mapped {
                return Err(if mapped { Errno::EINVAL } else { Errno::EIO });
            }
            each!(c => {
                c.set_policy(v as u8);
                c.frag_set = false;
            });
        }
        sc::SNDCTL_DSP_GETOSPACE | sc::SNDCTL_DSP_GETISPACE => {
            let c = chan_mut(&mut st, req == sc::SNDCTL_DSP_GETOSPACE).ok_or(Errno::EINVAL)?;
            let ready = c.ready();
            puti(
                arg,
                offset_of!(sc::AudioBufInfo, fragments),
                (ready / c.blksz.max(1)) as i32,
            );
            puti(
                arg,
                offset_of!(sc::AudioBufInfo, fragstotal),
                c.blkcnt as i32,
            );
            puti(arg, offset_of!(sc::AudioBufInfo, fragsize), c.blksz as i32);
            puti(arg, offset_of!(sc::AudioBufInfo, bytes), ready as i32);
        }
        sc::SNDCTL_DSP_NONBLOCK => st.nonblock = true,
        sc::SNDCTL_DSP_GETTRIGGER => {
            let mut t = 0;
            if st.play.as_ref().is_some_and(|c| c.running) {
                t |= sc::PCM_ENABLE_OUTPUT;
            }
            if st.rec.as_ref().is_some_and(|c| c.running) {
                t |= sc::PCM_ENABLE_INPUT;
            }
            puti(arg, 0, t as i32);
        }
        sc::SNDCTL_DSP_SETTRIGGER => {
            if let Some(c) = st.play.as_mut() {
                c.user_trigger = true;
                c.running = v as u32 & sc::PCM_ENABLE_OUTPUT != 0;
                if c.running && c.ring.used() > 0 {
                    c.started = true;
                }
            }
            if let Some(c) = st.rec.as_mut() {
                c.user_trigger = true;
                c.running = v as u32 & sc::PCM_ENABLE_INPUT != 0;
                if c.running {
                    c.started = true;
                }
            }
        }
        sc::SNDCTL_DSP_GETODELAY => {
            let c = st.play.as_ref().ok_or(Errno::EINVAL)?;
            puti(arg, 0, c.ring.used() as i32);
        }
        sc::SNDCTL_DSP_GETOPTR | sc::SNDCTL_DSP_GETIPTR => {
            let play = req == sc::SNDCTL_DSP_GETOPTR;
            let c = chan_mut(&mut st, play).ok_or(Errno::EINVAL)?;
            let total = c.ring.total_written();
            let _ = play;
            puti(arg, offset_of!(sc::CountInfo, bytes), total as i32);
            puti(
                arg,
                offset_of!(sc::CountInfo, blocks),
                (total / c.blksz.max(1) as u64) as i32,
            );
            puti(arg, offset_of!(sc::CountInfo, ptr), c.ring.head() as i32);
        }
        sc::SNDCTL_DSP_GETPLAYVOL | sc::SNDCTL_DSP_GETRECVOL => {
            let c = chan_mut(&mut st, req == sc::SNDCTL_DSP_GETPLAYVOL).ok_or(Errno::EINVAL)?;
            puti(
                arg,
                0,
                (u32::from(c.volume.0) | u32::from(c.volume.1) << 8) as i32,
            );
        }
        sc::SNDCTL_DSP_SETPLAYVOL | sc::SNDCTL_DSP_SETRECVOL => {
            let c = chan_mut(&mut st, req == sc::SNDCTL_DSP_SETPLAYVOL).ok_or(Errno::EINVAL)?;
            let l = Level::decode(v as u32);
            c.volume = (l.left, l.right);
            puti(arg, 0, l.encode() as i32);
        }
        sc::SNDCTL_DSP_GETCHANNELMASK => puti(arg, 0, 0x207),
        sc::SNDCTL_DSP_BIND_CHANNEL => return Err(Errno::EINVAL),
        sc::SNDCTL_DSP_COOKEDMODE | sc::SNDCTL_DSP_LOW_WATER => {}
        sc::SNDCTL_DSP_GET_CHNORDER | sc::SNDCTL_DSP_SET_CHNORDER => {
            if let Some(b) = arg.get_mut(..8) {
                b.copy_from_slice(&0x21u64.to_ne_bytes());
            }
        }
        sc::SNDCTL_DSP_GET_RECSRC | sc::SNDCTL_DSP_GET_PLAYTGT => puti(arg, 0, 0),
        sc::SNDCTL_DSP_SETDUPLEX
        | sc::SNDCTL_DSP_POST
        | sc::SNDCTL_DSP_SILENCE
        | sc::SNDCTL_DSP_SKIP
        | sc::SNDCTL_DSP_SETSYNCRO => {
            if req == sc::SNDCTL_DSP_POST {
                drop(st);
                d.kick();
                return Ok(Outcome::Done);
            }
        }
        sc::SNDCTL_DSP_HALT | sc::SNDCTL_DSP_HALT_INPUT | sc::SNDCTL_DSP_HALT_OUTPUT => {
            drop(st);
            d.halt(
                req != sc::SNDCTL_DSP_HALT_INPUT,
                req != sc::SNDCTL_DSP_HALT_OUTPUT,
            );
            d.wake();
            return Ok(Outcome::Done);
        }
        sc::SNDCTL_DSP_SYNC => {
            drop(st);
            d.kick();
            return Ok(Outcome::Sync);
        }
        sc::SNDCTL_DSP_GETERROR => {
            let (pu, ro) = (
                st.play.as_ref().map_or(0, |c| c.underruns),
                st.rec.as_ref().map_or(0, |c| c.overruns),
            );
            puti(arg, offset_of!(sc::AudioErrinfo, play_underruns), pu as i32);
            puti(arg, offset_of!(sc::AudioErrinfo, rec_overruns), ro as i32);
        }
        _ => return Err(Errno::EINVAL),
    }
    let _ = VPC_0DB;
    Ok(Outcome::Done)
}

#[allow(dead_code)]
fn unused(_: Dir) {}
