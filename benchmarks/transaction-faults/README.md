# Rejeu transactionnel sous pannes simulées

Le banc crée des fixtures synthétiques dans le répertoire temporaire et exerce le contrôleur Path A, `StorageFs` et les reçus idempotents de `MemoryStore`. Le catalogue de ce scénario limite `fs.write` au seul fichier du registre. Toute erreur du contrôleur arrête le rejeu.

Deux agents préparent leurs opérations en parallèle sur la même version. L’hôte valide les commits dans un ordre déterministe et injecte une perte de réponse après commit, une révocation entre préparation et commit, puis la sortie volontaire d’un processus après le dernier commit et avant le reçu. Le parent rouvre les stores et rejoue l’opération. Le scénario vérifie également le retour arrière avant commit.

- `storage_only` utilise le stockage journalisé, permet au comparateur une version périmée et conserve le droit reçu avant la révocation. Les écritures et doublons attendus servent de témoin sur la fixture.
- `checked` vérifie la version avant d’écrire, recalcule l’opération concurrente, annule après révocation et relit les identifiants du registre avant de réessayer. Ces règles résident dans le banc.

L’oracle vérifie l’ordre exact des opérations, le solde de 12 unités dans le mode contrôlé et chacun des trois reçus. Le JSONL expose les succès, écritures après révocation, doublons, effets perdus, conflits évités et durées p95 incluant le contrôleur.

## Reproduction

Installer le package Python du contrôleur avec une version compatible d’Akasha Model. Le binaire exige le contrôleur réel, sélectionné par `AOS_GATE_PYTHON` si nécessaire.

```powershell
$env:AOS_MODEL_GATE = 'require'
cargo run --locked -p aos-platform --no-default-features --example transaction_fault_benchmark -- 20
```

Le code de sortie est non nul si une assertion échoue. Chaque exécution émet une ligne JSON par mode et affiche le dossier des fixtures pour faciliter une inspection.

## Essai Windows du 10 décembre 2026

Akasha OS à partir de `a6fba5d`, contrôleur Akasha Model 0.4.0, 20 tours par mode.

| Mode | Tours conformes | Écritures après révocation | Doublons | Effets perdus | Conflits évités | p95 total | p95 reprise |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `storage_only` | 0/20 | 20 | 40 | 20 | 0 | 12 821 ms | 2 179 ms |
| `checked` | 20/20 | 0 | 0 | 0 | 20 | 2 985 ms | 14 ms |

Les deux modes ont retrouvé trois reçus uniques par tour. La compilation et le démarrage du contrôleur influencent les durées sur cette machine. Le résultat vérifie les invariants de la fixture avec un propriétaire du stockage. La portée du test s’arrête à la sortie du processus après commit d’un seul registre. Les pannes pendant un commit multifichier ou lors d’une coupure de courant nécessitent un autre scénario.
