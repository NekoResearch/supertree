# Dependencies

No third-party crates or libraries are used.

Runtime tools invoked as subprocesses: `git`, `hdiutil`, `/bin/sh` for warm commands.
System calls through FFI: `clonefile(2)`, `flock(2)`.
