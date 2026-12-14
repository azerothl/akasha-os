# Akasha OS : session d’agent native sous seL4

Cette cible **distincte de la Preview** lance un noyau seL4 et cinq domaines de
protection Microkit dans QEMU AArch64. Ce n’est ni un conteneur Linux ni une
émulation des décisions sur l’hôte. L’agent est déterministe : sa seule mission
est de rapprocher des montants reçus des montants attendus. L’hôte fournit
un terminal et, si demandé, un test automatisé de la liaison série.

## Démarrer l’image déjà construite

Dans le dossier contenant `loader.img`, avec `qemu-system-aarch64` dans le PATH :

```sh
qemu-system-aarch64 -machine virt,virtualization=on -cpu cortex-a53 -m 2G -nic none -display none -monitor none -serial stdio -device loader,file=loader.img,addr=0x70000000,cpu-num=0
```

Sous Windows, on peut aussi utiliser `py -3 run-agent.py --image loader.img`
dans le kit extrait (Python 3.9 ou plus). Sous Linux, remplacer `py -3` par
`python3`. Ajouter `--smoke` pour tester et quitter automatiquement. QEMU est
nécessaire dans les deux cas. Cette image brute se charge à l’adresse indiquée :
**pas** un disque, un ISO ni un installateur. Le test a été exécuté sous Linux,
pas sur un hôte Windows natif. Quitter avec Ctrl+C efface la session.

## Première mission

Après `aos>`, entrer les commandes une par une, sans les commentaires :

```text
goal 120:90 50:60 30:30
status
auto 1
report
approve 1
report
goal 2:1 5:6
revoke
approve 2
audit
report
```

1. L’agent lit les paires `attendu:reçu` (1 à 8, entiers 0 à 999999, unité
   commune). Le premier bilan doit être **200 / 180, écart −20, lignes 1 et 2**.
2. `auto 1` demande à l’agent d’approuver sa propre proposition. Le registre
   répond `DENIED`. Aucun bilan n’est enregistré avant `approve 1`.
3. Le deuxième bilan a un solde nul, mais deux écarts qui se compensent :
   les deux lignes doivent rester signalées. `revoke` supprime le droit
   d’écriture pour la session. Même l’opérateur ne peut plus valider le second
   bilan. `report` doit toujours afficher le premier.
4. `decline 2` permet d’abandonner la proposition. `help` liste les commandes.
   Redémarrer pour retrouver des droits neufs. Une tâche à la fois, le dernier
   rapport accepté et les huit derniers événements seulement, en RAM.

## Séparation des rôles et limites

Configuration statique : `agent.system`. Les appels protégés passent par seL4.
Le canal d’arrivée sert à distinguer le demandeur, pas un rôle fourni dans le
message. Aucune page de données modifiable n’est partagée entre ces services.

- **console** : seule détentrice de l’UART PL011 (IRQ 33). Elle reçoit les
  données, envoie la mission et affiche les résultats. Tout détenteur de la
  console est considéré comme opérateur : ce n’est pas une preuve d’identité.
- **agent** : demande les lignes de la mission, calcule les totaux et les
  écarts, propose un bilan et relit le résultat vérifié. Pas de canal direct
  vers le service de capacités ni l’UART.
- **ledger** : conserve la saisie de référence, recalcule indépendamment les
  totaux et les écarts par ligne, refuse une validation sans la bonne mission
  en attente et vérifie à nouveau le droit d’écriture lors de la décision.
- **bus → capkd** : route les appels vers le `CapStore` Rust `no_std` partagé
  avec Akasha. Les droits applicatifs sur `ram:/tasks/input` et
  `ram:/tasks/report` ne sont pas eux-mêmes des capacités noyau seL4.

Il ne s’agit pas du portage intégral de l’application hôte. Aucun modèle
d’inférence, dialogue libre, plugin FrontEditor, bureau Preview, GPU, réseau,
disque, système de fichiers, sauvegarde durable ou reprise après arrêt.
Pas de validation sur carte physique, de démarrage signé ni de revendication
de preuve formelle pour ces services ou cette configuration de QEMU.
Le test matériel historique `aos.system` reste une autre image.

## Reproduire depuis les sources

Hôte de construction : Linux x86-64, dans un chemin sans espace. Outils de
référence : Rust 1.94.0, LLVM Clang/LLD 19.1.7, GNU Make, Bash, Python 3 et
QEMU 10.0.13 (`qemu-system-arm` sur Debian). Installer les outils au préalable.
Depuis la racine du dépôt ou de l’archive des sources Akasha :

```sh
rustup toolchain install 1.94.0 --profile minimal --target aarch64-unknown-none
export RUSTUP_TOOLCHAIN=1.94.0
bash vm/sel4/bootstrap.sh
bash vm/sel4/build-agent.sh
python3 vm/sel4/run-agent.py
```

Le bootstrap peut demander sudo pour installer des paquets manquants via apt.
Si la chaîne est déjà installée, on peut s’en passer : vérifier le SHA-256
du SDK avant extraction et définir `MICROKIT_SDK` sur son répertoire absolu.
Le téléchargement initial des dépendances Rust et du SDK requiert Internet.
Le démarrage de l’image, lui, fonctionne hors ligne.

- [Microkit 2.3.0](https://docs.sel4.systems/releases/microkit/2.3.0),
  cible `qemu_virt_aarch64`, configuration `release`.
  [SDK linux-x86-64](https://github.com/seL4/microkit/releases/download/2.3.0/microkit-sdk-2.3.0-linux-x86-64.tar.gz)
  SHA-256 : `e12e507f72c87cbf5c514df9e9b0c66103b42298852f44c045d5729ea3de4f89`.
- [Manifeste](https://github.com/seL4/microkit-manifest/blob/2.3.0/default.xml) :
  seL4 `6e7c3b733d296cfd88d5fbf635c96e447a882374`,
  Microkit `8780fab8699f5aeec109b21325ff37c741736b24`.
  Initialiseur Rust : rust-sel4 `dbe6445d56059ed9a757e53c7137892aece1d179`
  d’après le fichier Cargo.lock de Microkit.

### Tests

```sh
cargo test --locked -p aos-caps -p aos-sel4-abi -p aos-sel4-capkd
python3 vm/sel4/run-agent.py --smoke --cycles 4200
bash vm/sel4/build-agent.sh --negative-control
python3 vm/sel4/run-agent.py --negative-control
```

Le premier test VM pilote le vrai terminal série (formats invalides, tâche
occupée, approbation périmée ou répétée, écarts compensés, refus et révocation).
Le témoin négatif fabrique une **autre image** dans `build/agent-fault` où
l’agent se trompe d’une unité. Le registre doit signaler `failed`, refuser
l’approbation et rester vide. L’image interactive normale n’inclut pas cette
faute. La sortie normale est `vm/sel4/build/agent/loader.img` ; son rapport
de composition Microkit est `vm/sel4/build/agent/report.txt`.
