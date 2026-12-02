# Journal des versions

## 0.2.0

### Nouveautés
- **Captures d'écran** (Alt+F11) : PNG pleine résolution, prises dans le flux de
  capture (aucun ralentissement), visionneuse intégrée (← / →, copier, favori).
- **Compression** 10 / 25 / 50 / 100 Mo (Discord, mail…) par l'encodeur matériel,
  annulable, jamais plus grosse que la source.
- **Favoris ★** : protégés du nettoyage automatique, filtre dans la galerie ;
  la marque suit les renommages (flux NTFS).
- **Limite d'espace** : au-delà, les plus anciens clips partent à la Corbeille.
- **Galerie** : sélection multiple (copier plusieurs fichiers d'un coup,
  Corbeille), filtres par jeu, miniatures chargées à la demande.
- **Son** : volume séparé système / micro, porte de bruit du micro, raccourci
  pour activer/couper le micro, état du micro dans la barre latérale.
- **Piste « micro seul »** optionnelle (2e piste audio pour le montage).
- **Préréglages de qualité** (Économe / Équilibré / Haute qualité).
- **Choix de l'écran** capturé ; détection du HDR (avertissement).
- **Intégration Windows** : icône, informations de version, manifeste (DPI par
  écran, chemins longs), raccourci du menu Démarrer, réparation automatique si
  l'exécutable est déplacé.
- **Alertes** : raccourci pris par une autre application (ex. overlay NVIDIA)
  ou invalide ; son d'erreur si un clip n'a pas pu être enregistré.
- `tools/package.ps1` : archive distribuable avec empreinte SHA-256.

### Corrections
- Découpe des vidéos d'autres logiciels (images B) : durée fausse → réencodage
  au débit de la source.
- Lecture de MP4 corrompus : allocation de plusieurs Go possible → bornée.
- Écran capturé débranché : image figée → redémarrage sur un autre écran.
- Fichiers `.part` laissés par un échec d'écriture ou un arrêt brutal : supprimés.
- Redémarrages en boucle si l'encodeur est indisponible : espacés jusqu'à 5 min.
- Paramètres écrasant un changement de micro fait depuis l'icône.
- Cache de miniatures jamais nettoyé.
- Hauteur encodée supérieure à l'écran : image agrandie inutilement → jamais d'agrandissement.

### Mesures
- Enregistreur : 0,6-1,6 % CPU, ~40 Mo ; sauvegarde d'un clip de 30 s en < 100 ms.
- Aucune fuite sur 2 h (mémoire hors buffer stable, handles et threads stables).
- Synchro A/V : +3 à +22 ms (médiane 5 ms).

## 0.1.0
- Enregistreur de replay (WGC → H.264 QuickSync zéro copie, WASAPI → AAC),
  muxer MP4 maison, raccourci global, icône de notification.
- Interface séparée (egui) : galerie, lecteur avec découpe sans réencodage,
  paramètres appliqués à chaud.
