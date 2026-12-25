[English](README.md) · **Français**

# Plugin Docker de SSHRUST

Plugin officiel de SSHRUST : gérer le moteur Docker d’un serveur **par sa connexion SSH**.
Rien n’est installé sur le serveur ; SSHRUST joint `/var/run/docker.sock` par SSH
(`direct-streamlocal`) et le plugin ne voit jamais un secret.

- Conteneurs : groupés par projet compose, recherche, filtres, processeur et mémoire en direct, actions sur une ligne ou sur plusieurs conteneurs à la fois.
- Fiche d’un conteneur : journal en direct (recherche, alertes seules, pause, heures), processeur, mémoire, réseau et disque, variables (masquées tant que vous ne les demandez pas), montages, réseaux, processus ; renommer, changer les limites, mettre en pause, tuer, supprimer.
- Nouveau conteneur, ou modifier et recréer : image, commande, ports, volumes, variables, limites. Le nouveau est préparé d’abord ; s’il est refusé ou s’arrête aussitôt, l’ancien est remis en place.
- Images, volumes, réseaux : liste, suppression (deux clics).
- Projets compose : liste, `up -d`, redémarrage, mise à jour des images, `down` (deux clics), avec la sortie de la commande.
- « Shell » dans un conteneur en marche : SSHRUST vous demande confirmation, puis ouvre un onglet terminal avec `docker exec -it`.
- Sans le socket transféré, la même chose par `docker system dial-stdio`, et `sudo` après une fenêtre de SSHRUST.
- Hôte choisi parmi ceux où vous avez coché Docker dans la carte du plugin ; le dernier est retenu.

Permissions : `docker` (donnée hôte par hôte ; l’accès à Docker est un accès root sur ce serveur),
`hosts.read` (noms des hôtes, jamais un secret), `storage` (l’hôte retenu).

Compilation : `cargo build --release --target wasm32-unknown-unknown`.
Tests : `cargo test`.
Essayer avant une release : `sh scripts/install-dev.sh` (Linux, macOS) ou `powershell -ExecutionPolicy Bypass -File scripts\install-dev.ps1` (Windows).

Développé ici, à part du dépôt SSHRUST : le travail va dans la branche `dev`, `main` contient ce qui est publié.
La version 0.3.0 demande un SSHRUST avec l’API de plugins 0.5 (après la v0.4.1). Un tag `vX.Y.Z` compile, signe (clé « plugins » de SSHRUST) et publie une release.
