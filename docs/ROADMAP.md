# Lugus Transfer : où j'en suis et ce qui vient

Mes notes de travail sur Lugus Transfer : l'état du projet, mes choix et la suite.
Dernière mise à jour : 15 décembre 2026 (v0.4.1 : harmonisation avec Bandua, vouvoiement et tests des textes).

## Le projet

Lugus Transfer est mon application gratuite de transfert de rushes, pour Windows et macOS. Elle envoie des fichiers vidéo très lourds directement d'un ordinateur à l'autre, avec un lien et un code, sans serveur à maintenir. Chaque fichier est relu sur le disque du destinataire et comparé à la source, et un MHL est écrit à l'arrivée.

Je ne voulais pas d'un énième service de transfert avec un serveur au milieu et un stockage temporaire : je voulais que les rushes aillent d'une machine à l'autre, et rien d'autre, avec le même niveau de vérification que sur le plateau. Le fonctionnement ressemble à un petit client BitTorrent privé : un lien, une recherche dans la DHT, puis une connexion directe.

Lugus est le dieu messager des Celtibères, dieu des chemins et des échanges. Noctiluca, la déesse lunaire de la côte tartessienne, donne son nom au module de découverte réseau et au mode de transfert de nuit.

C'est l'application sœur de **Bandua** (déchargement), de **Bandua MHL Companion** (contrôle des rushes reçus) et d'**Ataecina** (récupération et réparation).

- Dépôt : https://github.com/tetsujin28/lugus-transfer (public)
- Site : https://tetsujin28.github.io
- Version : v0.4.1 (pré-version bêta), préparée le 15 décembre 2026 : interface française au vouvoiement, tests des textes en trois langues, tests Windows et macOS sur GitHub à la demande (étiquette « tests »). v0.4.0 le 13 décembre, v0.3.0 le 22 novembre, v0.2.0 le 16 novembre

## Feuille de route, par ordre de priorité

### 1. Première version (V0.1) ✅ fait
- ✅ Découverte par la DHT Mainline (pkarr), connexion QUIC avec iroh, directe quand c'est possible, sinon par les relais publics d'iroh, chiffrée de bout en bout
- ✅ Lien `lugus://r/<clé>` et code `NNNN-mot-C` (liste de 2048 mots, chiffre de contrôle de Damm), 3 essais par code avec un délai croissant, nouveau code sans changer de lien, lien valable 24 h
- ✅ Authentification SPAKE2 liée aux clés des deux machines et à la session TLS
- ✅ Transfert par blocs de 4 Mio, 4 fichiers en parallèle, proxys et annexes d'abord
- ✅ Écriture en `.lugus-part` avec journal `.lugus-journal`, relecture sans cache reprise de Bandua, comparaison de chaque bloc et du fichier entier au BLAKE3 de la source, renommage seulement après vérification
- ✅ Reprise exacte après n'importe quelle coupure, avec le même avancement affiché des deux côtés
- ✅ MHL 1.1 en xxHash64 à l'arrivée, qui n'écrase jamais un MHL existant ; accusé de réception authentifié
- ✅ Choix des fichiers à l'envoi et à la réception (originaux, proxys, annexes, fichier par fichier)
- ✅ Dépôt d'un dossier, d'un fichier ou de plusieurs fichiers d'un même dossier ; disque sans nom reçu sous `Rushes_<date>`
- ✅ Information claire à chaque étape : étapes numérotées, phrase d'état, badge « En ligne » quand le lien est publié, vérification visible après 100 %, MHL et accusé
- ✅ Recherche de l'expéditeur relancée toute seule pendant 90 s (au lieu de l'erreur « No addressing information »)
- ✅ Anti-veille, mode Noctiluca (réception programmée, puis veille ou extinction)
- ✅ Interface en français, anglais et espagnol, y compris les messages d'erreur du moteur
- ✅ README, mode d'emploi avec captures annotées, page sur le site

### 1 bis. Version 0.2 : plusieurs sources
- ✅ Envoyer des rushes qui viennent de plusieurs endroits (deux disques, ou deux dossiers placés à des endroits différents) en un seul lien
- ✅ Chaque dépôt ou choix s'ajoute à ce qui est déjà là au lieu de le remplacer ; une ✕ par source, et « Tout retirer » pour recommencer
- ✅ À l'arrivée : un dossier `Rushes_<date>` avec un sous-dossier par source, nommé comme le dossier ou le disque (`_2` si deux sources ont le même nom)
- ✅ Un dossier déjà inclus dans un dossier ajouté n'est pas envoyé deux fois
- ✅ La ligne de commande accepte plusieurs chemins : `lugus send <chemin> <chemin>`

### 1 ter. Version 0.3 : version et réglages ✅ fait
- ✅ Numéro de version en haut à droite ; au lancement, une seule requête à GitHub (pré-versions comprises) ; « vX.Y.Z disponible » et clic vers la page des Releases ; silence hors ligne
- ✅ Fenêtre de réglages (roue dentée) avec « Vérifier les nouvelles versions », désactivable
- ✅ Même fonction dans Bandua, Bandua MHL Companion et Ataecina

### 1 quater. Version 0.4 : fiabilité, débit à distance, confort ✅ fait
Douze améliorations, chacune dans sa pull request (#10 à #19), toutes compilées et testées.

Fiabilité :
- ✅ Un fichier en échec n'arrête plus la livraison : les autres continuent, bilan « vérifiés / en échec » des deux côtés, MHL des seuls fichiers vérifiés. Cas concernés : fichier modifié ou illisible chez l'expéditeur, fichier différent du même nom déjà à destination (jamais écrasé), relecture qui ne correspond pas. Une coupure réseau ou une erreur d'écriture arrête toujours toute la session, qui peut reprendre.
- ✅ Espace libre vérifié avant de recevoir : affiché à l'écran de choix, bouton bloqué si la sélection ne tient pas, contrôle aussi en mode Noctiluca et en ligne de commande (marge de 64 Mio).
- ✅ Codes d'erreur stables dans le moteur (22 codes) : l'interface traduit par le code, plus par la reconnaissance des phrases françaises.
- ✅ Test complet en local (`crates/transfer/tests/session_complete.rs`) : vrai expéditeur, vrai destinataire, lien et code, coupure en plein transfert puis reprise ; vérifie fichiers identiques, MHL, accusé, absence de fichiers temporaires, et le temps de reprise.

Reprise :
- ✅ Reprise rapide : l'expéditeur garde l'état du hash tous les 1 Gio et ne relit plus le fichier depuis le début ; un fichier déjà vérifié n'est pas relu tant que l'application reste ouverte (sauf si sa taille ou sa date change).
- ✅ Reconnexion après une coupure : 0,1 s après « Arrêter » (connexion fermée proprement), 10 s après un plantage ou une coupure réseau (délai d'inactivité de QUIC ramené de 30 à 10 s). Avant : environ 30 s dans les deux cas. Une nouvelle connexion arrivée pendant une livraison est tenue en attente, sans rien lui envoyer.

Débit :
- ✅ Fenêtres QUIC agrandies (16 Mio par flux, 64 Mio par connexion). Mesuré avec `crates/noctiluca/examples/bench_quic.rs` (aller-retour simulé) : un fichier seul passe de 35 à 216 Mo/s à 30 ms, de 14 à 110 Mo/s à 80 ms, de 7,7 à 61 Mo/s à 150 ms.
- ✅ Lecture source en avance, dans un fil à part (+16 à +46 % sur la préparation des blocs, `crates/transfer/examples/bench_source.rs`) ; le hash ne bloque plus les fils réseau.
- ✅ Limite de débit réglable (Réglages, de 10 à 500 Mbit/s, et `--limit` en ligne de commande), appliquée tout de suite, même pendant un transfert.

Confort :
- ✅ Notification du système à la fin (réception, livraison, erreur), avec ou sans son.
- ✅ Relais signalé : case « Chemin » en orange et explication après 10 s de relais.
- ✅ Résumé de livraison à copier ou à enregistrer en texte (rien n'est écrit d'office dans le dossier des rushes).
- ✅ Temps restant lissé, vérification comprise, avec l'heure de fin prévue ; débit moyen affiché à la fin (y compris pour de très petits fichiers comme les `.ale`).

Protocole version 2 : l'accusé de réception liste les fichiers en échec. Un lien de Lugus 0.3 est refusé proprement (« version incompatible ») : les deux machines doivent être à jour.

### 2. Tests en conditions réelles ✅ premiers tests faits
- Transferts entre mon PC et mon Mac, à distance, sur des réseaux différents (fibre, 4G, réseau d'hôtel ou de bureau très fermé) pour voir quand le relais prend le relais
- Provoquer les pannes : couper le réseau, mettre en veille, débrancher le disque de destination, fermer la fenêtre, relancer très vite
- Gros volumes : une journée de tournage complète, plusieurs centaines de Go, la nuit en mode Noctiluca
- Faire tester une bêta à quelques collègues (monteurs, DIT)

### 3. Prochaines étapes
- Vidéo de présentation : voix off, captures de l'interface, schémas du fonctionnement (montage dans DaVinci Resolve)
- Décider du partage : lien et code séparés (aujourd'hui), lien simple façon WeTransfer, ou choix au moment d'envoyer
- Plus tard : lien réservé à une machine (contact enregistré), pour un seul message sans code
- Mesurer BBR face à Cubic sur des réseaux qui perdent des paquets (4G, Wi-Fi d'hôtel)

### 4. Mis de côté
- Signature des applications (Windows et macOS), pour supprimer l'avertissement au premier lancement
- Une boîte aux lettres facultative (sur un serveur à soi) pour déposer les rushes quand les deux machines ne peuvent pas être allumées en même temps
- Historique des envois et des réceptions
- Remettre Linux le jour où je pourrai le tester

## Mes choix

- **Aucun serveur à maintenir.** La découverte passe par la DHT publique de BitTorrent ; les relais publics d'iroh ne servent qu'en dernier recours, et ne voient que des données chiffrées.
- **Le code ne voyage jamais.** SPAKE2 : un attaquant qui a le lien n'a que 3 essais, et l'expéditeur ne révèle sa preuve qu'après avoir vérifié celle du destinataire.
- **La vérification se fait sur le disque, pas en mémoire.** Même relecture sans cache que Bandua : une correction faite dans `rawio.rs` est à reporter dans Bandua, et inversement.
- **La liste de mots ne change jamais** : la position du mot entre dans le chiffre de contrôle du code.
- **Deux canaux pour le lien et le code**, rappelés dans l'interface.
- **Un lien sert à une livraison**, d'une machine à une seule autre.
- **Mesurer avant de régler.** Les fenêtres QUIC et la lecture en avance n'ont été changées qu'après des mesures, gardées dans les messages de commit et ci-dessus ; les bancs restent dans le dépôt pour refaire les mesures entre de vraies machines.

## Pistes écartées

- **QR code du lien** : retiré, le lien se copie et s'envoie, le QR code n'apportait rien.
- **Stockage temporaire sur un serveur** façon service de transfert : contraire à l'idée de départ.
- **Contre-vérification par l'expéditeur** de la liste des empreintes de l'accusé : la comparaison est déjà faite par le destinataire avec les empreintes de l'expéditeur. À rouvrir si besoin.
- **Plusieurs destinataires pour un même lien, ou entraide entre destinataires** façon BitTorrent : écarté, Lugus reste strictement de machine à machine, pour la sécurité.
- **Mise à jour automatique en un clic** : demande une clé de signature propre à l'updater (à ne jamais perdre), des fichiers en plus dans la compilation, et ne marche pas pour la version portable. Le badge qui ouvre la page de téléchargement suffit.
- **Phrase sur le capot des portables** dans l'interface : jugée incompréhensible, l'explication est dans le mode d'emploi.
- **Collage intelligent du lien et du code** (remplir les deux champs à partir d'un message collé) : abandonné.
- **Un lien et un code réunis mais chiffrés** : n'apporte aucune sécurité, puisque Lugus lui-même saurait les lire ; seul un lien réservé à une machine protégerait vraiment un message unique.
- **Une nouvelle connexion qui remplace l'ancienne** après une coupure : plus rapide, mais une autre machine qui aurait le code pourrait prendre la suite en plein transfert. Retenu à la place : arrêt propre et délai d'inactivité court.

## Aide-mémoire

```
cargo test --workspace --exclude lugus-app     # moteur, sans l'application
cargo run -p lugus-cli -- send <dossier>
cargo run -p lugus-cli -- receive <lien> --code <code> --dest <dossier>
cd src-tauri && cargo tauri dev                # lancer l'application
python docs/tools/captures.py                  # captures du mode d'emploi (mode démo)
python docs/tools/annoter.py                   # cadres et pastilles, images du README
cargo test -p lugus-transfer --test session_complete   # session complète avec coupures (~20 s)
cargo run --release -p lugus-noctiluca --example bench_quic -- --rtt 30 --streams 1 --config lugus
cargo run --release -p lugus-transfer --example bench_source -- <fichier>
```

Publier une version : changer le numéro dans `Cargo.toml` (version du workspace) et `src-tauri/tauri.conf.json` (la valeur par défaut de `ui/app.js` peut suivre), mettre à jour ce fichier, puis Dom crée la Release `vX.Y.Z` sur GitHub : la compilation se lance et y attache les fichiers.
