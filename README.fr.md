[English](README.md) · **Français**

# Plugin Docker de SSHRUST

Plugin officiel de SSHRUST : gérer le moteur Docker d’un serveur **par sa connexion SSH**.
Rien n’est installé sur le serveur ; SSHRUST joint `/var/run/docker.sock` par SSH
(`direct-streamlocal`) et le plugin ne voit jamais un secret.

- Conteneurs : en marche ou tous, démarrer, arrêter, redémarrer, statistiques, supprimer (deux clics), journal en direct.
- Images, volumes, réseaux : liste, suppression (deux clics).
- Projets compose : liste, `up -d`, redémarrage, mise à jour des images, `down` (deux clics), avec la sortie de la commande.
- « Shell » dans un conteneur en marche : SSHRUST vous demande confirmation, puis ouvre un onglet terminal avec `docker exec -it`.
- Sans le socket transféré, la même chose par `docker system dial-stdio`, et `sudo` après une fenêtre de SSHRUST.
- Hôte choisi parmi ceux où vous avez coché Docker dans la carte du plugin ; le dernier est retenu.

Permissions : `docker` (donnée hôte par hôte ; l’accès à Docker est un accès root sur ce serveur),
`hosts.read` (noms des hôtes, jamais un secret), `storage` (l’hôte retenu).

Compilation : `cargo build --release --target wasm32-unknown-unknown`.
Tests : `cargo test`.

Développé dans le dépôt SSHRUST (`plugins/docker`), publié ici. Un tag `vX.Y.Z` compile, signe (clé « plugins » de SSHRUST) et publie une release.
