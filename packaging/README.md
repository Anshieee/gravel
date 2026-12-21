# Packaging

Two scripts, both Linux-first:

- `install.sh` installs Gravel for the current user from a checkout or from an
  unpacked release archive: the binary into `~/.local/bin`, a desktop entry into
  `~/.local/share/applications`, the icon into the hicolor theme, and the
  `gravel://` and `t3code://` URL schemes, so a deep link opened from anywhere
  reaches the app (`gravel --open gravel://thread/<id>`, which forwards to a
  running instance through its instance socket).
- `package.sh` builds the release archive:
  `dist/gravel-<version>-<arch>-<os>.tar.gz`, containing `bin/gravel`,
  `share/applications/gravel.desktop`, the icon, `install.sh` and this README.
  Unpack it anywhere and run `./install.sh`.

```sh
cargo build --release --bin gravel
packaging/package.sh            # dist/gravel-0.1.0-<arch>-linux.tar.gz
tar -xzf dist/gravel-*.tar.gz -C /tmp
/tmp/gravel-*/install.sh
```

Options: `--bin PATH` to package or install a particular build, `--prefix DIR`
to change where the binary goes. Everything else follows `XDG_DATA_HOME` and
`XDG_CONFIG_HOME`, which is what a desktop session reads.

Uninstall by deleting the four paths `install.sh` prints.

Not done: Windows and macOS packaging (the desktop entry is Linux-only, and
those platforms need a registry key or a `CFBundleURLTypes` entry for the
scheme), code signing, and an auto-update path - the update pill reads a release
feed but installs nothing.
