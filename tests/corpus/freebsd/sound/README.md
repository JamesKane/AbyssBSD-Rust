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
| `snd-dummy-sysctl.txt` | Run last: it sets `hw.snd.verbose` and `default_unit`, which would show in every file after it |

The real machine's equivalent is `tests/corpus/x870e/freebsd/sound-probe.txt` (stock `snd_hda` on the X870E's
three controllers). Not yet recorded: `sndstat`'s nvlist requests (`SNDSTIOC_*`; `sndctl -j` shows what they return); `mmap` of a
channel buffer, triggers with data flowing, and sync groups; FreeBSD's own `sys/sound` kyua results; `SND`
events for `devd` on a hot unplug.
