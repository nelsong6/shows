# Shows remote

The terminal remote now lives in its own repository:
[shows-remote](https://forgejo.romaine.life/ordos/shows-remote).
Its [usage](https://forgejo.romaine.life/ordos/shows-remote/src/branch/main/docs/usage.md)
and [client contract](https://forgejo.romaine.life/ordos/shows-remote/src/branch/main/docs/remote-control.md)
are maintained there. The existing `shows-remote` command and at-menu entry
launch the independently installed native client.

The desktop owns playback, NAS state, GPU preview capture and the protocol-1
HTTP/SSE contract. The `shows-control` crate that defines it is a library of ordos,
[ordos/shows-control](https://forgejo.romaine.life/ordos/shows-control): the desktop pins its
release tag, and the remote takes it inside ordos. Desktop releases contain the player and libmpv;
remote releases contain the client and signed installers. Neither release
requires rebuilding the other application.
