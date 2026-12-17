# Dependencies

No third-party crates or libraries are used.

Runtime tools invoked as subprocesses: `git`, `/bin/sh` for warm commands.

- macOS backend: `hdiutil`; system calls through FFI: `clonefile(2)`, `flock(2)`.
- Linux backend: `btrfs`, `mkfs.btrfs`, `mount`, `umount`; system call through FFI:
  `flock(2)`.
