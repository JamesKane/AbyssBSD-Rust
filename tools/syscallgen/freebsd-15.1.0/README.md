# FreeBSD 15.1's system call list

`syscalls.master` is `sys/kern/syscalls.master` from FreeBSD's `release/15.1.0` tag, unchanged.
It is the input of `cargo xtask syscallgen`: the ABI target is FreeBSD 15.x
([ADR-0004](../../../docs/adr/0004-abi-target.md)). `../freebsd-src` is 16.0-CURRENT, whose list
differs, in which calls capability mode allows among other things.

The file carries no licence header of its own. `COPYRIGHT`, from the same tag, covers it.

Both fetched on 2026-11-30 from `raw.githubusercontent.com/freebsd/freebsd-src/release/15.1.0/`.

```
4d674cec4b2d0e8be0a2a23a5fa08a76b3c8b1f4008d529b9cd957870dc46df2  syscalls.master
4bb0fdcd07d8a7774ba71faecf86d7db64d7a8574ee395f51a86d629c39f77cc  COPYRIGHT
```
