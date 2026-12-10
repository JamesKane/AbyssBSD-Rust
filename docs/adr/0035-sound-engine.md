# ADR-0035: Sound: one engine with two faces, FreeBSD 15.1 as recorded, true reported delay, rerouting only on request

- Status: Proposed (awaiting the owner; A0's exit asks that it be accepted)
- Date: 2026-12-10

## Context

[AUDIO.md](../AUDIO.md) designs sound for Release 2 ([ADR-0033](0033-release-2-scope.md)). Its stage A0
asks for FreeBSD 15.1's behavior to be recorded and for an ADR that settles §12 questions 1 and 2.
The recording exists: `tests/corpus/freebsd/sound/` holds the no-device text, `snd_dummy` and
`snd_hda` attach and tools, the sysctl trees, the list of 15.1's own `sys/sound` tests, and
request results (`soundreq-*.txt`) for the file operations and the `SNDCTL_DSP_*`,
`SNDCTL_*INFO` and `SOUND_MIXER_*` requests. `tests/corpus/x870e/freebsd/sound-probe.txt` has the
same machine's hardware under stock `snd_hda`.

The ABI target is FreeBSD userland ([ADR-0004](0004-abi-target.md)), which plays and records
through `sound(4)`. The desktop wants more than `sound(4)` expresses: another program's volume,
honest latency, streams that follow the default device.

## Decision

1. **One sound engine in the kernel, with two faces**: FreeBSD's `sound(4)` (`/dev/dsp*`,
   `/dev/mixer*`, `/dev/sndstat`, `hw.snd`, `dev.pcm`, `devd` `SND` events) and a native stream
   interface (`/dev/sound`). A `/dev/dsp` channel and a native stream are the same object in the
   same device graph, mixed once. There is no sound server and no second authority over a device
   (AUDIO.md §2).
2. **FreeBSD 15.1 as recorded is the reference** for the `sound(4)` face, not 16-CURRENT's tree.
   Differential tests compare with the corpus; FreeBSD's own `sys/sound` tests run through kyua and
   are compared with 15.1's results.
3. **Additions only.** New names only: `/dev/sound`, new `hw.snd.*` and `dev.pcm.*` entries, new
   `devd` events. No existing request number, structure, or default changes. Each addition and each
   deviation below is listed in [compat-deviations.md](../compat-deviations.md). A program that never
   opens `/dev/sound` cannot tell this system from FreeBSD, except by decision 4.
4. **Reported delay is the true delay** (question 1). `SNDCTL_DSP_GETODELAY` and the matching
   `sndstat` and `dev.pcm` figures include the mixing parent's buffer and every converter on the
   path, where FreeBSD's leaves them out. The request's definition is the delay until a sample
   written now is heard, and clients use it to synchronize sound with picture. Everything else
   about the request is as recorded. It is a listed deviation, and the differential test for it
   states the difference instead of expecting equality.
5. **`sound(4)` streams follow the default device only on request** (question 2). A new sysctl,
   `hw.snd.follow_default`, is **0 by default**, so a channel stays on the unit it opened and fails
   when that device detaches, as on FreeBSD (its hot-unload test expects this). With it set to 1,
   a stream opened on the default is rerouted at a cycle boundary when the default changes or
   its device departs, keeping its ring. The desktop's profile sets it to 1; that setting is a
   listed deviation. Native streams are always rerouted.
6. **Questions 3 to 8 stay open**, each decided when its stage needs it: `virtual_oss` and `cuse`
   (not before the native face exists), capture consent (A3, with the desktop's permission
   model), a scheduler deadline class (after missed-cycle diagnostics), MIDI timestamps (A6),
   signal processors (when a board needs one), and per-jail devices (A3).

## Consequences

- A1 builds `lib/pcm`, `sys/sound` and `snd-dummy` against the corpus; the delay deviation is one
  case in its differential suite and the only one expected to differ.
- Decision 4 may surprise a program that compensates for FreeBSD's short figure. The default is
  reversible by one commit (report FreeBSD's figure on the `sound(4)` face), because the engine
  computes both.
- Decision 5 means the desktop works around a detach only once its profile is installed; a bare
  system behaves as FreeBSD does.
- The recording gaps (`sndstat` nvlist requests, `mmap` and triggers with data flowing, sync groups,
  kyua results, hot-unplug events) are closed before the stage that depends on each, not before
  this ADR is accepted.
