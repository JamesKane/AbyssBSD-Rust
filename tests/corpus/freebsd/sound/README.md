# FreeBSD 15.1 sound recordings (docs/AUDIO.md section 5.2, stage A0)

`cargo xtask --remote freebsd-record --sound` boots stock FreeBSD 15.1-RELEASE three times and runs the
same list of commands each time (`SOUND_RECORDINGS` in `xtask/src/perf.rs`). One file per command.
Nothing plays a sound.

| Directory | Machine |
|---|---|
| `qemu-nodevice/` | QEMU with no sound hardware: the text a machine with no device prints, and `snd_dummy` alone |
| `qemu-hda/` | QEMU with `ich9-intel-hda` and `hda-duplex` (no host sound): the A2 vehicle. FreeBSD loads `snd_hda` itself (`devmatch`), so `pcm0` is the codec and `snd_dummy` loads as `pcm1` |
| `bhyve-hda/` | bhyve `12,hda` with no backend. **The controller attaches (`hdac0`) but bhyve makes no codec without a host back end** (`play=` or `rec=` naming a host sound device), so no `pcm` appears. The A2 performance gate in bhyve needs one; the build server's `/dev/dsp*` are its own hardware, which a recording would have to claim, so that is for the user to decide |

| File | What it holds |
|---|---|
| `modules-available.txt` | Loaded modules, and the sound modules 15.1 has (`snd_dummy`, `snd_hda`, `snd_uaudio`, ...) |
| `sndstat-no-device.txt`, `tools-no-device.txt` | `/dev/sndstat`, `mixer` and `sndctl` with no device: "No devices installed.", `mixer: (null): no such mixer`, `sndctl: no soundcards attached` (both status 1) |
| `man-pages.txt`, `kyua-sound-tests.txt` | The manual pages, and 15.1's `tests/sys/sound`: `mmap` (2 cases), `pcm_read_write` (3), `polling` (3), `sndstat` (2) |
| `sysctl-hw-snd-before.txt` | `hw.snd.*` with its descriptions |
| `snd-dummy-load-unload.txt` | `kldload`/`kldunload` of `snd_dummy` with `devd`'s events, `kldstat -v`, the attach and detach lines |
| `snd-dummy-tools.txt` | The device nodes (`dsp.dummy` link, `dspN`, `mixerN`), `sndctl` (text, verbose, JSON) and `mixer` including errors and status codes |
| `snd-hda-attach.txt`, `snd-hda-sysctl.txt`, `snd-hda-hdaa-tree.txt`, `snd-hda-tools.txt` | The HD Audio attach lines, `dev.pcm`, `dev.hdac*`, the full `dev.hdaa` widget tree, tools |
| `both-sndstat.txt` | Both drivers at once: unit numbers and the default |
| `soundreq-default.txt`, `soundreq-dummy.txt` | Request results, from `soundreq.c` (built on the server, run from the script disk): for `/dev/dsp` and `/dev/mixer`, and for `snd_dummy` (`/dev/dsp.dummy`). Each line is a call, what was sent, what came back, `rc` and `errno`. The file operations: open modes and their `EBADF`s, a unit that does not exist, writes of 0, 1, 3 and 4096 bytes, a format change after a write, `poll`, a nonblocking read; the `SNDCTL_DSP_*` requests with in-range and out-of-range arguments (`SPEED`, `CHANNELS`, `SETFMT`, `SETFRAGMENT`, `POLICY`, the triggers, volumes, channel order); `SNDCTL_SYSINFO`, `AUDIOINFO`, `ENGINEINFO`, `CARDINFO`, `MIXERINFO`; every `SOUND_MIXER_*` read and the writes with their read-backs. Positions and delays print only their status. After them, `## kernel messages`: `dmesg`'s lines from the run (FreeBSD complains once on a rate it cannot set) |
| `soundflow.txt` | From `soundflow.c`: the `/dev/sndstat` nvlist requests (`SNDSTIOC_*`, with the whole `dsps` nvlist dumped; adding or flushing user devices answers `EPERM` on a read-only descriptor, as FreeBSD's `sndstat_ioctl` does (`FWRITE` is required), and works on a read-write one; a device needs a node, a description, both channel counts, and rates and formats for each direction it has. User devices belong to the open file: `GET_DEVS` on it lists them, another descriptor does not see them. The text a `read` gives did not list the added device, before or after `SNDSTIOC_REFRESH_DEVS` (after it, a rewound `read` gave nothing); not chased), synchronization groups (`SYNCGROUP`, `SYNCSTART`), triggers and readiness with data flowing (what a write, `SYNC` and `HALT` do to the trigger and the free space; `poll` on a full and a drained channel; capture), and `mmap` of a channel buffer (lengths, protections and offsets that work and those that fail). Time-dependent values print as yes or no |
| `soundflow-unplug.txt` | `snd_dummy` unloaded under an open channel: `kldunload` succeeds, the next `write` fails `ENXIO`, `/dev/dsp` is gone, and `devd` sees `DEVFS` `CREATE`/`DESTROY` for `dsp0`, `mixer0`, `dsp.dummy`, `midi0.0` and `SND` `CONN` `NODEV` |
| `kyua-sound-results.txt` | FreeBSD 15.1's own `sys/sound` tests run against `snd_dummy`: 10 of 10 pass (`mmap` 2, `pcm_read_write` 3, `polling` 3, `sndstat` 2). `hotunload.sh` is not in 15.1 |
| `snd-dummy-sysctl.txt` | Run last: it sets `hw.snd.verbose` and `default_unit`, which would show in every file after it |

The real machine's equivalent is `tests/corpus/x870e/freebsd/sound-probe.txt` (stock `snd_hda` on the X870E's
three controllers). Nothing known is left to record for A1. A hot unplug of a real (non-module) device is recorded when the A2 vehicle can detach one.
