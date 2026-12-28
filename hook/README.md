# roselet-hook

Small program that runs on your server, in a container, and redeploys Docker Compose stacks from
Git: when GitHub calls it (webhook), or by looking at the repository from time to time.

**In progress**: the Docker plugin will install it and fill in its settings. No image is
published yet.

## How it works

1. A call to its address is accepted only if it is signed with the secret of one of the linked
   stacks. The path and the arguments do not matter, so **one address serves every stack**, even
   behind a proxy or a tunnel that needs its own path or argument.
2. It reads the branch and puts its files in `<folder>/stacks/<stack>`. Only the files tracked by
   Git are replaced: a `.env` or a data folder you added stays.
3. It runs `docker compose up -d`. The last 20 deployments are kept, with the end of their output.

No public address? Leave the webhook out and give a number of minutes: the repository is then
checked regularly and nothing is opened on the server.

## Good to know

- It controls Docker, so it can do anything on the server, and so can **anyone who can push to a
  linked branch**. Link only repositories you trust, and protect that branch.
- It speaks plain HTTP: put it behind HTTPS. GitHub sends the calls signed, not secret.
- Its folder must have the same path on the server and in the container (default:
  `/opt/roselet-hook`), so that `./config` in a compose file finds the right folder.
- Works with GitHub, and with Gitea and Forgejo, which sign the same way. Public repositories
  only for now.
- Docker 19.03 or later, on amd64, arm64 or ARMv7.

`roselet-hook help` lists its commands and settings.
