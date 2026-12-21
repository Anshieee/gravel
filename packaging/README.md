# Packaging

`install.sh` installs Gravel for the current user: the binary into
`~/.local/bin`, a desktop entry into `~/.local/share/applications`, the icon
into the hicolor theme, and the `gravel://` and `t3code://` URL schemes, so a
deep link opened from anywhere reaches the app (`gravel --open
gravel://thread/<id>`, which forwards to a running instance through its
instance socket).

```sh
cargo build --release --bin gravel
packaging/install.sh
```

Options: `--bin PATH` to install a particular build, `--prefix DIR` to change
where the binary goes. Everything else follows `XDG_DATA_HOME` and
`XDG_CONFIG_HOME`, which is what a desktop session reads.

Uninstall by deleting the four paths it prints.

Not done yet: a distributable archive or an installer for Windows and macOS
(the desktop entry is Linux-only), and code signing.
