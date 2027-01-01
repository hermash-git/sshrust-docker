[English](README.md) · **Français**

# Plugin Docker de Roselet

Plugin officiel de Roselet : gérer le moteur Docker d’un serveur **par sa connexion SSH**.
Rien n’est installé sur le serveur, sauf le récepteur de webhooks si vous le demandez ; Roselet joint `/var/run/docker.sock` par SSH
(`direct-streamlocal`) et le plugin ne voit jamais un secret.

- Vue d’ensemble, la première page : conteneurs à regarder (défaillants, mémoire dépassée, en erreur), charge du serveur, plus gourmands, place à récupérer, activité des dernières 24 heures en direct.
- Conteneurs : groupés par projet compose, recherche, filtres, processeur et mémoire en direct, actions sur une ligne ou sur plusieurs conteneurs à la fois.
- Fiche d’un conteneur : journal en direct (recherche, alertes seules, pause, heures), processeur, mémoire, réseau et disque, variables (masquées tant que vous ne les demandez pas), montages, réseaux, processus ; renommer, changer les limites, mettre en pause, tuer, supprimer.
- Nouveau conteneur, ou modifier et recréer : image, commande, ports, volumes, variables, limites. Le nouveau est préparé d’abord ; s’il est refusé ou s’arrête aussitôt, l’ancien est remis en place.
- Images : qui les utilise, taille, mises à jour disponibles (comparées avec le registre à votre demande), téléchargement avec avancement et annulation, historique, étiquettes.
- Volumes : taille, qui les utilise, création, parcours en lecture seule (par un petit conteneur temporaire, supprimé à la fermeture).
- Réseaux : sous-réseau, conteneurs reliés et leur adresse, création.
- Nettoyage des images, du cache de construction, des volumes et des réseaux : taille estimée avant, noms exacts à confirmer, place libérée après.
- Stacks (projets compose) : démarrer, redémarrer, télécharger les images, `down` (confirmé), conteneurs de la stack, options et sortie en direct d’un déploiement, historique des déploiements (aussi ceux d’un autre outil, vus quand le plugin est ouvert ou à sa prochaine ouverture) et date de création de chaque conteneur.
- Fichiers compose et `.env` modifiés sur place, aussi pour une stack créée par un outil en conteneur (Dockhand, Portainer…) si ses fichiers sont sur le même serveur : numéros de ligne, couleurs, annulation ; réseaux et volumes non définis, ports sensibles ouverts à tous, variables manquantes… trouvés pendant la frappe, avec une correction quand elle est sûre ; Docker vérifie le fichier avant qu’il soit enregistré et déployé. Valeurs du `.env` masquées jusqu’à votre demande. Un fichier changé sur le serveur n’est jamais écrasé sans vous montrer les différences.
- Git et webhooks (onglet Stacks) : un petit conteneur, le récepteur, installé avec un bouton, redéploie une stack depuis son dépôt Git à chaque push, ou en vérifiant le dépôt régulièrement, même quand Roselet est fermé. Une seule adresse publique sert toutes les stacks ; l’adresse, le secret et les étapes pour GitHub ou GitLab sont donnés, avec « Déployer maintenant », la sortie des 20 derniers déploiements et un nouveau secret à tout moment. Un dépôt privé est lu avec une clé faite pour chaque stack, en lecture seule. Une stack sans dépôt peut avoir ses images mises à jour par un simple appel. Il contrôle Docker, donc ne reliez que des dépôts de confiance : voir [`hook/`](hook/README.md).
- Boutons « précédent » et « suivant » de la souris (Roselet avec l’API des plugins 0.6) : ils suivent les pages visitées. Un formulaire ouvert garde votre saisie, et les modifications d’une stack ne sont jamais abandonnées sans question.
- « Shell » dans un conteneur en marche : Roselet vous demande confirmation, puis ouvre un onglet terminal avec `docker exec -it`.
- Sans le socket transféré, la même chose par `docker system dial-stdio`, et `sudo` après une fenêtre de Roselet.
- Hôte choisi parmi ceux où vous avez coché Docker dans la carte du plugin ; le dernier est retenu.
- Quand le noyau du serveur ne compte pas la mémoire des conteneurs (réglage d’origine d’un Raspberry Pi), le plugin additionne celle de leurs processus et l’affiche avec « ≈ ». Pour le chiffre exact, ajoutez `cgroup_enable=memory cgroup_memory=1` à la ligne de `/boot/firmware/cmdline.txt`, puis redémarrez-le.

Permissions : `docker` (donnée hôte par hôte ; l’accès à Docker est un accès root sur ce serveur),
`docker.files` (fichiers compose et `.env` des stacks, sur les mêmes hôtes), `hosts.read` (noms des hôtes, jamais un secret), `storage` (l’hôte retenu, l’historique des déploiements et l’adresse publique du récepteur).

Compilation : `cargo build --release --target wasm32-unknown-unknown`.
Tests : `cargo test`.
Essayer avant une release : `sh scripts/install-dev.sh` (Linux, macOS) ou `powershell -ExecutionPolicy Bypass -File scripts\install-dev.ps1` (Windows).

Développé ici, à part du dépôt Roselet : le travail va dans la branche `dev`, `main` contient ce qui est publié.
La version 0.4.0 demande un Roselet avec l’API des plugins 0.6 (après la v0.6.0). Un tag `vX.Y.Z` compile, signe (clé « plugins » de Roselet) et publie une release.
