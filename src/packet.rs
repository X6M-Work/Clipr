//! Paquet compressé (H.264 Annex B ou AAC brut) tel que stocké dans le ring buffer.

use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct Packet {
    /// Données compressées. `Arc` : copier le ring buffer ne copie pas les octets.
    pub data: Arc<[u8]>,
    /// Horodatage de présentation, base QPC en 100 ns.
    pub pts: i64,
    /// Durée en 100 ns.
    pub duration: i64,
    /// Image-clé (IDR) pour la vidéo ; toujours vrai pour l'audio.
    pub key: bool,
}
