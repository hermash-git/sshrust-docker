**English** · [Français](README.fr.md)

# SSHRUST Docker plugin

Official SSHRUST plugin: manage the Docker engine of a server **through its SSH connection**.
Nothing is installed on the server; SSHRUST reaches `/var/run/docker.sock` over SSH
(`direct-streamlocal`) and the plugin never sees a secret.

- Containers: grouped by compose project, search, filters, live CPU and memory, actions on a row or on several containers at once, statistics, live log.
- Images, volumes, networks: list, delete (two clicks).
- Compose projects: list, `up -d`, restart, pull, `down` (two clicks), with the command output.
- "Shell" in a running container: SSHRUST asks you, then opens a terminal tab with `docker exec -it`.
- Without the forwarded socket, the same through `docker system dial-stdio`, and `sudo` after a SSHRUST window.
- Host chosen among the hosts where you ticked Docker in the plugin card; the last one is remembered.

Permissions: `docker` (given host by host; Docker access is root access on that server),
`hosts.read` (host names, never a secret), `storage` (the remembered host).

Build: `cargo build --release --target wasm32-unknown-unknown`.
Tests: `cargo test`.

Developed here, apart from the SSHRUST repository: work goes to the `dev` branch, `main` holds what is published.
Version 0.3.0 needs a SSHRUST with plugin API 0.5 (later than v0.4.1). A tag `vX.Y.Z` builds, signs (SSHRUST plugins key) and publishes a release.
