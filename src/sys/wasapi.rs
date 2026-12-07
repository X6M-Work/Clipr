//! Capture audio WASAPI en mode partagé : loopback (son système ou processus
//! ciblé Windows 11) ou micro.
//!
//! On demande directement du PCM 16 bits / 48 kHz / stéréo avec
//! `AUTOCONVERTPCM | SRC_DEFAULT_QUALITY` : Windows insère le convertisseur
//! de fréquence et le matriçage de canaux, ce qui évite d'écrire un
//! rééchantillonneur et unifie le format du son système et du micro.
//! Lecture par interrogation (toutes les 20 ms) plutôt que par événement :
//! en loopback, l'événement n'est pas signalé quand aucun son ne joue.

use std::mem::{size_of, ManuallyDrop};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use windows::core::{implement, Interface, HSTRING};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, IAgileObject, IAgileObject_Impl, BLOB, CLSCTX_ALL};
use windows::Win32::System::Variant::VT_BLOB;

use crate::audio_mix::{ticks_to_index, MixBuf, SourceClock, CHANNELS, RATE};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    SystemLoopback,
    /// Périphérique de communication par défaut (ex. « JBL Quantum610 Wireless Chat »,
    /// SteelSeries Chat, Astro Voice…), capturé en plus lorsqu'il diffère de `eConsole`.
    CommunicationsLoopback,
    Microphone,
}

impl SourceKind {
    pub fn is_loopback(self) -> bool {
        matches!(self, Self::SystemLoopback | Self::CommunicationsLoopback)
    }
}

/// ID du périphérique par défaut Windows (`capture`: micro, `communications`: rôle `eCommunications`).
pub fn default_device_id(capture: bool, communications: bool) -> Option<String> {
    // SAFETY: appel COM lecture seule sur thread MTA ; PWSTR libérée dans `device_id`.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let flow = if capture { eCapture } else { eRender };
        let role = if communications { eCommunications } else { eConsole };
        let dev = enumerator.GetDefaultAudioEndpoint(flow, role).ok()?;
        device_id(&dev)
    }
}

/// Suit les changements de périphériques par défaut via `IMMNotificationClient`
/// au lieu de les redemander à Windows chaque seconde.
pub struct DeviceWatcher {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    changed: Arc<AtomicBool>,
}

impl DeviceWatcher {
    pub fn new() -> Result<Self> {
        let changed = Arc::new(AtomicBool::new(true));
        let client: IMMNotificationClient = DeviceNotify { changed: changed.clone() }.into();
        // SAFETY: appels COM sur thread MTA ; le callback est désinscrit dans Drop.
        let enumerator: IMMDeviceEnumerator = unsafe {
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            e.RegisterEndpointNotificationCallback(&client).context("RegisterEndpointNotificationCallback")?;
            e
        };
        Ok(Self { enumerator, client, changed })
    }

    /// Vrai (une fois) si un périphérique par défaut ou l'état d'un
    /// périphérique a changé depuis le dernier appel ; vrai au premier appel.
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }

    pub fn default_id(&self, capture: bool, communications: bool) -> Option<String> {
        let flow = if capture { eCapture } else { eRender };
        let role = if communications { eCommunications } else { eConsole };
        // SAFETY: appel COM lecture seule ; PWSTR libérée dans `device_id`.
        unsafe { device_id(&self.enumerator.GetDefaultAudioEndpoint(flow, role).ok()?) }
    }
}

impl Drop for DeviceWatcher {
    fn drop(&mut self) {
        // SAFETY: même enumerator et même client que l'inscription.
        unsafe {
            let _ = self.enumerator.UnregisterEndpointNotificationCallback(&self.client);
        }
    }
}

#[implement(IMMNotificationClient)]
struct DeviceNotify {
    changed: Arc<AtomicBool>,
}

impl IMMNotificationClient_Impl for DeviceNotify_Impl {
    fn OnDeviceStateChanged(&self, _: &windows::core::PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.changed.store(true, Ordering::Release);
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &windows::core::PCWSTR) -> windows::core::Result<()> {
        self.changed.store(true, Ordering::Release);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &windows::core::PCWSTR) -> windows::core::Result<()> {
        self.changed.store(true, Ordering::Release);
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, _: EDataFlow, _: ERole, _: &windows::core::PCWSTR) -> windows::core::Result<()> {
        self.changed.store(true, Ordering::Release);
        Ok(())
    }
    fn OnPropertyValueChanged(
        &self,
        _: &windows::core::PCWSTR,
        _: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub default: bool,
}

/// Énumère les périphériques audio actifs (`capture = false` → sorties, `true` → micros).
pub fn list_devices(capture: bool) -> Vec<AudioDevice> {
    let mut out = Vec::new();
    // SAFETY: appels COM lecture seule ; les pointeurs PWSTR sont libérés via CoTaskMemFree.
    unsafe {
        let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return out;
        };
        let flow = if capture { eCapture } else { eRender };
        let default_id = enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .ok()
            .and_then(|d| device_id(&d))
            .unwrap_or_default();
        let Ok(collection) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let count = collection.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(dev) = collection.Item(i) else { continue };
            let Some(id) = device_id(&dev) else { continue };
            let name = device_name(&dev);
            let default = !default_id.is_empty() && id == default_id;
            out.push(AudioDevice { id, name, default });
        }
    }
    out.sort_by(|a, b| b.default.cmp(&a.default).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out
}

pub struct AudioSource {
    pub kind: SourceKind,
    pub device_id: String,
    /// Repli « toutes les applications sauf Clipr » (process loopback en
    /// exclusion) : couvre aussi les autres sorties, dont celle des communications.
    pub all_apps: bool,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    clock: SourceClock,
    /// Plus grande avance (récente) des horodatages sur l'heure de lecture.
    max_lead: Option<i64>,
    /// Porte de bruit (micro) et tampon de travail, créés à la demande.
    gate: Option<crate::gate::NoiseGate>,
    scratch: Vec<i16>,
}

impl AudioSource {
    /// Ouvre un endpoint WASAPI (`device_id` vide = périphérique par défaut du rôle).
    pub fn open(kind: SourceKind, target_id: &str) -> Result<Self> {
        // SAFETY: appels COM séquentiels (thread MTA) ; `wfx` vit pendant Initialize.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).context("MMDeviceEnumerator")?;
            let flow = if kind.is_loopback() { eRender } else { eCapture };
            let role = if kind == SourceKind::CommunicationsLoopback { eCommunications } else { eConsole };
            let device = if !target_id.is_empty() {
                match enumerator.GetDevice(&HSTRING::from(target_id)) {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::warn!(?kind, target_id, "périphérique choisi introuvable ({e}), repli sur le défaut");
                        enumerator
                            .GetDefaultAudioEndpoint(flow, role)
                            .with_context(|| format!("aucun périphérique par défaut pour {kind:?}"))?
                    }
                }
            } else {
                enumerator
                    .GetDefaultAudioEndpoint(flow, role)
                    .with_context(|| format!("aucun périphérique par défaut pour {kind:?}"))?
            };
            let actual_id = device_id(&device).unwrap_or_default();
            let name = device_name(&device);
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).context("IAudioClient")?;
            let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if kind.is_loopback() {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            Self::init_client(kind, actual_id, client, flags, &name)
        }
    }

    /// Ouvre un flux WASAPI Process Loopback (Windows 11) limité à l'arbre de
    /// processus `pid` (exclut navigateur, musique, Discord…).
    pub fn open_process_loopback(pid: u32) -> Result<Self> {
        if pid == 0 {
            bail!("PID nul pour process loopback");
        }
        let client = activate_process_loopback_client(pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)?;
        let label = format!("PID {pid} (process loopback)");
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // SAFETY: client WASAPI activé sur thread MTA.
        match unsafe { Self::init_client(SourceKind::SystemLoopback, String::new(), client.clone(), flags, &label) } {
            Ok(src) => Ok(src),
            Err(_) => {
                // Repli sans AUTOCONVERTPCM si le driver loopback n'accepte que LOOPBACK pur.
                // SAFETY: réessai avec un nouveau client activé proprement.
                let client2 = activate_process_loopback_client(pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)?;
                unsafe {
                    Self::init_client(
                        SourceKind::SystemLoopback,
                        String::new(),
                        client2,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        &label,
                    )
                }
            }
        }
    }

    /// Son de toutes les applications sauf Clipr (process loopback en
    /// exclusion, Windows 11), quel que soit le périphérique de sortie. Repli
    /// quand Windows refuse le loopback d'une sortie : certains casques en mode
    /// 7.1 virtuel (JBL Quantum, pilotes de son spatial) renvoient
    /// `0x887C001E` à `IAudioClient::Initialize`, même au format natif.
    pub fn open_all_apps_loopback() -> Result<Self> {
        let pid = std::process::id();
        let mode = PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE;
        let label = "toutes les applications sauf Clipr (process loopback)";
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // SAFETY: clients WASAPI activés sur ce thread MTA, un par essai.
        let mut src = unsafe {
            Self::init_client(SourceKind::SystemLoopback, String::new(), activate_process_loopback_client(pid, mode)?, flags, label)
                .or_else(|_| {
                    let client = activate_process_loopback_client(pid, mode)?;
                    Self::init_client(SourceKind::SystemLoopback, String::new(), client, AUDCLNT_STREAMFLAGS_LOOPBACK, label)
                })?
        };
        src.all_apps = true;
        Ok(src)
    }

    unsafe fn init_client(
        kind: SourceKind,
        device_id: String,
        client: IAudioClient,
        flags: u32,
        name: &str,
    ) -> Result<Self> {
        let block = (CHANNELS * 2) as u16;
        let wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE as u32,
            nAvgBytesPerSec: RATE as u32 * block as u32,
            nBlockAlign: block,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // Tampon de 200 ms : large marge si le thread est retardé.
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &wfx, None)
            .context("IAudioClient::Initialize")?;
        let capture: IAudioCaptureClient = client.GetService().context("IAudioCaptureClient")?;
        client.Start().context("IAudioClient::Start")?;
        let latency = client.GetStreamLatency().unwrap_or(0);
        tracing::info!(?kind, %name, latency_ms = latency as f64 / 1e4, "capture audio démarrée");
        Ok(Self {
            kind,
            device_id,
            client,
            capture,
            clock: SourceClock::new(),
            max_lead: None,
            gate: None,
            scratch: Vec::new(),
            all_apps: false,
        })
    }

    /// Lit tous les paquets disponibles et les place dans le mixeur.
    /// `also` : second mixeur recevant les mêmes échantillons (piste séparée jeu ou micro).
    /// `muted` : draine le tampon WASAPI sans rien injecter dans le mixeur (Push-to-Talk relâché).
    pub fn read_into(
        &mut self,
        mix: &mut MixBuf,
        mut also: Option<&mut MixBuf>,
        volume_percent: u32,
        noise_gate: bool,
        muted: bool,
    ) -> Result<()> {
        if noise_gate != self.gate.is_some() {
            self.gate = noise_gate.then(crate::gate::NoiseGate::default);
        }
        // SAFETY: GetBuffer/ReleaseBuffer appariés ; on ne lit que
        // `frames * CHANNELS` échantillons i16 depuis le pointeur WASAPI,
        // valide jusqu'à ReleaseBuffer.
        unsafe {
            loop {
                let pending = self.capture.GetNextPacketSize().context("GetNextPacketSize")?;
                if pending == 0 {
                    return Ok(());
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut qpc = 0u64;
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
                    .context("GetBuffer")?;
                let n = frames as i64;
                let stamp = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 || qpc == 0 {
                    crate::clock::now_100ns()
                } else {
                    qpc as i64 // déjà en 100 ns sur la base QPC
                };
                if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                    self.clock.reset();
                }
                // En loopback, l'horodatage QPC désigne l'instant où le
                // périphérique jouera le son (casque sans fil : +10 à +40 ms),
                // pas celui où le jeu l'a émis.
                let now = crate::clock::now_100ns();
                let lead = stamp + n * crate::clock::TICKS_PER_SEC / RATE - now;
                let decayed = self.max_lead.map_or(lead, |m| m - n * crate::clock::TICKS_PER_SEC / RATE / 1000);
                let max = decayed.max(lead);
                self.max_lead = Some(max);
                let stamp = stamp - max.max(0);
                let at = self.clock.place(ticks_to_index(stamp), n);
                tracing::trace!(kind = ?self.kind, frames, flags, lag_ms = (crate::clock::now_100ns() - stamp) / 10_000, "paquet audio");
                if !muted && volume_percent > 0 && flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && !data.is_null() && n > 0 {
                    let samples = std::slice::from_raw_parts(data as *const i16, frames as usize * CHANNELS);
                    let processed: &[i16] = match self.gate.as_mut() {
                        Some(g) => {
                            self.scratch.clear();
                            self.scratch.extend_from_slice(samples);
                            g.process(&mut self.scratch);
                            &self.scratch
                        }
                        None => samples,
                    };
                    mix.add_scaled(at, processed, volume_percent);
                    if let Some(m) = also.as_deref_mut() {
                        m.add_scaled(at, processed, volume_percent);
                    }
                }
                self.capture.ReleaseBuffer(frames).context("ReleaseBuffer")?;
            }
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivationHandler {
    tx: Mutex<Option<mpsc::Sender<Result<super::Agile<IAudioClient>>>>>,
}

impl IAgileObject_Impl for ActivationHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(&self, op: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let res = (|| -> Result<super::Agile<IAudioClient>> {
            let op = op.ok().context("operation nul")?;
            let mut hr = windows::core::HRESULT(0);
            let mut iface = None;
            // SAFETY: GetActivateResult écrit dans hr et iface selon le contrat COM.
            unsafe { op.GetActivateResult(&mut hr, &mut iface).context("GetActivateResult")? };
            hr.ok().context("activation audio process loopback refusée")?;
            let unk = iface.context("interface IAudioClient absente")?;
            Ok(super::Agile(unk.cast::<IAudioClient>().context("cast IAudioClient")?))
        })();
        if let Ok(mut guard) = self.tx.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(res);
            }
        }
        Ok(())
    }
}

fn activate_process_loopback_client(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: mode,
            },
        },
    };
    // ManuallyDrop évite que PropVariantClear ne tente de CoTaskMemFree notre
    // structure allouée sur la pile (`params`).
    let mut pv = ManuallyDrop::new(PROPVARIANT::default());
    // SAFETY: champs union du PROPVARIANT initialisés pour VT_BLOB avant passage en lecture seule.
    unsafe {
        (*pv.Anonymous.Anonymous).vt = VT_BLOB;
        (*pv.Anonymous.Anonymous).Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast(),
        };
    }
    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler =
        ActivationHandler { tx: Mutex::new(Some(tx)) }.into();
    // SAFETY: `params` et `pv` restent valides jusqu'à la fin de ActivateAudioInterfaceAsync
    // (et même jusqu'au retour du handler) ; `handler` implémente IAgileObject.
    let _op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*pv as *const PROPVARIANT),
            &handler,
        )
        .context("ActivateAudioInterfaceAsync (Windows 11 requis)")?
    };
    rx.recv_timeout(Duration::from_secs(3))
        .context("délai dépassé pour ActivateAudioInterfaceAsync")?
        .map(|a| a.0)
}

fn device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: GetId alloue une PWSTR libérée immédiatement après conversion.
    unsafe {
        let p = device.GetId().ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Nom lisible du périphérique (pour les logs et l'UI) ; « ? » en cas d'échec.
fn device_name(device: &IMMDevice) -> String {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::System::Com::STGM_READ;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    // PKEY_Device_FriendlyName (défini ici pour éviter une feature entière).
    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    // SAFETY: lecture d'une propriété ; la chaîne allouée est libérée après copie.
    unsafe {
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else { return "?".into() };
        let Ok(value) = store.GetValue(&FRIENDLY_NAME) else { return "?".into() };
        let Ok(p) = PropVariantToStringAlloc(&value) else { return "?".into() };
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

impl Drop for AudioSource {
    fn drop(&mut self) {
        // SAFETY: arrêt du flux sur un client initialisé.
        let _ = unsafe { self.client.Stop() };
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn device_watcher_reports_initial_change_once() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let w = super::DeviceWatcher::new().expect("watcher");
        assert!(w.take_changed(), "premier appel : lecture initiale");
        assert!(!w.take_changed());
        // Même réponse que la requête directe (aucun périphérique → None des deux côtés).
        assert_eq!(w.default_id(false, false), super::default_device_id(false, false));
    }

    /// Le repli « toutes les applications » s'ouvre (Windows 11, aucune lecture).
    #[test]
    #[ignore]
    fn all_apps_loopback_opens() {
        let _com = crate::sys::com::ComGuard::init_mta().unwrap();
        let mut src = super::AudioSource::open_all_apps_loopback().expect("process loopback en exclusion");
        assert!(src.all_apps && src.device_id.is_empty());
        // Lecture d'une seconde : rien n'est gardé, seul le niveau est affiché.
        let mut mix = crate::audio_mix::MixBuf::new(crate::audio_mix::ticks_to_index(crate::clock::now_100ns()) - crate::audio_mix::RATE / 5);
        let mut pcm = Vec::new();
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            src.read_into(&mut mix, None, 100, false, false).expect("lecture");
            mix.take_until(crate::audio_mix::ticks_to_index(crate::clock::now_100ns()) - crate::audio_mix::RATE / 5, &mut pcm);
        }
        let peak = pcm.iter().map(|v: &i16| v.unsigned_abs()).max().unwrap_or(0);
        println!("{} échantillons, pic {peak}", pcm.len());
    }
}
