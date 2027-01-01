**English** · [Français](README.fr.md)

# Roselet Docker plugin

Official Roselet plugin: manage the Docker engine of a server **through its SSH connection**.
Nothing is installed on the server, except the webhook receiver if you ask for it; Roselet reaches `/var/run/docker.sock` over SSH
(`direct-streamlocal`) and the plugin never sees a secret.

- Overview, the first page: containers that need attention (unhealthy, out of memory, failed), load of the server, biggest consumers, space to reclaim, live activity of the last 24 hours.
- Containers: grouped by compose project, search, filters, live CPU and memory, actions on a row or on several containers at once.
- Container card: live log (search, alerts only, pause, times), CPU, memory, network and disk, variables (masked until you ask), mounts, networks, processes; rename, change limits, pause, kill, delete.
- New container, or edit and recreate one: image, command, ports, volumes, variables, limits. The new container is prepared first; if it is refused or stops at once, the old one is put back.
- Images: who uses them, size, updates available (compared with the registry when you ask), download with progress and cancel, history, tags.
- Volumes: size, who uses them, create, browse in read-only (through a small temporary container, removed when you close).
- Networks: subnet, connected containers and their address, create.
- Clean up images, build cache, volumes and networks: the estimated size before, the exact names to confirm, the space freed after.
- Stacks (compose projects): start, restart, pull, `down` (confirmed), containers of the stack, options and live output of a deployment, history of the deployments (also those of another tool, seen while the plugin is open or at its next opening) and creation date of each container.
- Compose files and `.env` edited in place, also for a stack made by a tool in a container (Dockhand, Portainer…) as long as its files are on the same server: line numbers, colours, undo; undefined networks and volumes, sensitive ports open to everyone, missing variables… found while typing, with a correction when it is safe; Docker checks the file before it is saved and deployed. `.env` values hidden until you ask. A file changed on the server is never overwritten without showing you the differences.
- Git and webhooks (Stacks tab): a small container, the receiver, installed with one button, redeploys a stack from its Git repository on every push, or by checking the repository regularly, even while Roselet is closed. One public address serves every stack; address, secret and steps for GitHub or GitLab are given, with "Deploy now", the output of the last 20 deployments, a new secret at any time. Private repositories are read with a key made for each stack, read-only. A stack without a repository can have its images updated by a simple call. It controls Docker, so link only repositories you trust: see [`hook/`](hook/README.md).
- Back and forward buttons of the mouse (Roselet with plugin API 0.6): they follow the pages you visited. An open form keeps what you typed, and unsaved changes of a stack are never dropped without asking.
- "Shell" in a running container: Roselet asks you, then opens a terminal tab with `docker exec -it`.
- Without the forwarded socket, the same through `docker system dial-stdio`, and `sudo` after a Roselet window.
- Host chosen among the hosts where you ticked Docker in the plugin card; the last one is remembered.
- When the kernel of the server does not count the memory of containers (default of a Raspberry Pi), the plugin adds up the memory of their processes and shows it with “≈”. For the exact figure, add `cgroup_enable=memory cgroup_memory=1` to the line of `/boot/firmware/cmdline.txt`, then restart it.

Permissions: `docker` (given host by host; Docker access is root access on that server),
`docker.files` (compose files and `.env` of the stacks, on the same hosts), `hosts.read` (host names, never a secret), `storage` (the remembered host, deployment history and public address of the receiver).

Build: `cargo build --release --target wasm32-unknown-unknown`.
Tests: `cargo test`.
Try it before a release: `sh scripts/install-dev.sh` (Linux, macOS) or `powershell -ExecutionPolicy Bypass -File scripts\install-dev.ps1` (Windows).

Developed here, apart from the Roselet repository: work goes to the `dev` branch, `main` holds what is published.
Version 0.4.0 needs a Roselet with plugin API 0.6 (after v0.6.0). A tag `vX.Y.Z` builds, signs (Roselet plugins key) and publishes a release.
