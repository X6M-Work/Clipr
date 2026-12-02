//! Création du device D3D11 partagé par la capture, la conversion et l'encodage.
//!
//! Un seul `ID3D11Device` pour tout le pipeline : c'est la condition du zéro
//! copie (une texture n'est utilisable que sur le device qui l'a créée).
//! Comme WGC (thread du pool), le video processor et le MFT H.264 (thread
//! d'encodage) utilisent le même contexte immédiat depuis des threads
//! différents, on active la protection multithread du device.

use anyhow::{Context, Result};
use windows::core::Interface;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;

#[derive(Clone)]
pub struct D3d {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

impl D3d {
    pub fn new() -> Result<Self> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut level = D3D_FEATURE_LEVEL::default();
        // SAFETY: les pointeurs de sortie pointent sur des variables locales valides.
        // Adaptateur par défaut = l'Iris Xe (seul GPU de la machine cible).
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut level),
                Some(&mut context),
            )
        }
        .context("D3D11CreateDevice")?;
        let device = device.context("D3D11CreateDevice: device nul")?;
        let context = context.context("D3D11CreateDevice: contexte nul")?;

        let mt: ID3D11Multithread = device.cast().context("ID3D11Multithread")?;
        // SAFETY: méthode COM sur une interface valide.
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
        tracing::info!(feature_level = level.0, "device D3D11 créé");
        Ok(Self { device, context })
    }

    /// Enveloppe WinRT du device, exigée par le frame pool WGC.
    pub fn winrt_device(&self) -> Result<IDirect3DDevice> {
        let dxgi: IDXGIDevice = self.device.cast()?;
        // SAFETY: `dxgi` est une interface DXGI valide du même objet device.
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .context("CreateDirect3D11DeviceFromDXGIDevice")?;
        Ok(inspectable.cast()?)
    }
}
