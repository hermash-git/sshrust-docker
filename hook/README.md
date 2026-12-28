# roselet-hook

Small program that runs on your server, in a container, and redeploys Docker Compose stacks from
Git: when GitHub or GitLab calls it (webhook), or by looking at the repository from time to time. It
can also update the images of a stack that has no repository.

The Docker plugin installs it and fills in its settings: Stacks tab, "Git and webhooks". Its image,
`ghcr.io/hermash-git/roselet-hook`, is built from this folder by GitHub (`hook.yml`) and holds no
secret.

## How it works

1. A call to its address is accepted only if it proves that it knows the secret of one of the linked
   stacks. The path and the arguments do not matter, so **one address serves every stack**, even
   behind a proxy or a tunnel that needs its own path or argument.
2. It reads the branch and puts its files in `<folder>/stacks/<stack>`. Only the files tracked by
   Git are replaced: a `.env` or a data folder you added stays.
3. It runs `docker compose up -d`. The last 20 deployments are kept, with the end of their output.

No public address? Leave the webhook out and give a number of minutes: the repository is then
checked regularly and nothing is opened on the server.

## Private repositories

Give their SSH address (`git@github.com:me/app.git`). The receiver makes a key for that stack and
shows its public half: add it to the repository as a **read-only deploy key**. The private half stays
in `<folder>/keys` and no password or token of your account is ever on the server. The identity of the
Git server is remembered at the first connection; if it changes later, reading fails.

## Stacks without a repository

The images are downloaded again and only the services that are running are replaced, if their image
changed. The compose files stay where they are. The call is a simple `POST` with the secret of the
stack in the address (`?key=…`) or, better when the caller allows it, in an `Authorization: Bearer …`
header. An address can end up in logs: this secret can only start an update, and it is refused for
stacks linked to Git.

- The compose files must be on the server. Some tools keep them inside their own container: use
  their own webhook, or link the stack to Git.
- Variables that were given on the command line, and not in a `.env`, are not known here.
- Images of a private registry that needs a password are not handled.

## Good to know

- It controls Docker, so it can do anything on the server, and so can **anyone who can push to a
  linked branch**. Link only repositories you trust, and protect that branch.
- It speaks plain HTTP: put it behind HTTPS. GitHub signs its calls, but GitLab and the simple calls
  send the secret itself.
- Its folder must have the same path on the server and in the container (default:
  `/opt/roselet-hook`), so that `./config` in a compose file finds the right folder.
- Works with GitHub and GitLab, and with Gitea and Forgejo, which sign like GitHub.
- Docker 19.03 or later, on amd64, arm64 or ARMv7.

`roselet-hook help` lists its commands and settings.
