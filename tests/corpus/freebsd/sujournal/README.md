# A journal FreeBSD wrote

`segments.bin` is the first nine segments (ten 512-byte sectors) of the `.sujournal` of a 64 MiB
file system `newfs -j` made (32 KiB blocks, 4 KiB fragments), as FreeBSD 15.1-RELEASE's kernel
wrote them on the build server; every segment carries the mount's `fs_mtime`, 1796252226. The
commands, each made to reach the journal with `fsync`:

```sh
dd if=/rescue/rescue of=a bs=32k count=20 conv=fsync    # inode 5: 12 blocks, an indirect block, 8 more
mkdir d; echo hi > d/x; fsync d/x d                     # inodes 6528 and 6529
mv d/x d/y; fsync d
ln d/y z; fsync .
rm d/y; fsync d
dd if=/rescue/rescue of=b bs=1k count=3 conv=fsync      # inode 6
```

`lib/fs/ufs`'s journal tests read it: the layout of segments and records, the link counts a
`mkdir`, a rename, a link, and a removal record, and how an indirect block is numbered. The bytes of
a record after its last field are whatever FreeBSD's kernel memory held.
