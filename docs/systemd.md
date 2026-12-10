# Run the watcher as a systemd user service

The optional `cliprust.service` runs `wl-paste --watch cliprust store` while
your graphical session is active. Use it with a Wayland session that starts
`graphical-session.target` and provides `WAYLAND_DISPLAY` to the systemd user
manager. For sessions that manage autostart themselves, use the compositor
startup command in the [README](../README.md#get-started).

## Install and enable

1. Install `wl-clipboard` and `cliprust`. The service includes Cargo's default
   install directory (`~/.cargo/bin`) and standard system binary directories
   in its `PATH`.
2. Stop any existing `wl-paste --watch cliprust store` watcher and remove its
   autostart entry, such as a Hyprland `exec-once` line. Each running watcher
   processes the same clipboard events.
3. From the repository root, install the unit and reload the user manager:

   ```sh
   install -Dm644 systemd/cliprust.service "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/cliprust.service"
   systemctl --user daemon-reload
   ```

   If you installed cliprust under a custom Cargo root, run
   `systemctl --user edit cliprust.service` and set the full search path in a
   drop-in, replacing `/path/to/cargo-root` with your install root:

   ```ini
   [Service]
   Environment="PATH=/path/to/cargo-root/bin:/usr/local/bin:/usr/bin:/bin"
   ```

4. In your Wayland session, check that the target is active, then enable the
   watcher for this session and future logins:

   ```sh
   systemctl --user is-active graphical-session.target
   systemctl --user enable --now cliprust.service
   systemctl --user status cliprust.service
   ```

If the unit was skipped because `WAYLAND_DISPLAY` was missing, run the
following from a terminal in the active Wayland session. Configure your
session to import the variable before starting the target on future logins.

```sh
systemctl --user import-environment WAYLAND_DISPLAY
systemctl --user start cliprust.service
```

To stop the watcher and disable it for future logins, run
`systemctl --user disable --now cliprust.service`.
