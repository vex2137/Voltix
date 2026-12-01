use std::collections::HashSet;

use crate::models::telemetry::GpuTelemetry;
#[cfg(target_os = "linux")]
use crate::platform::linux::{drm::LinuxDrmProvider, nvml::NvmlProvider};

/// Unified multi-vendor GPU telemetry provider interface.
/// Each backend returns normalized `GpuTelemetry` entries and skips PCI slots
/// already claimed by a higher-priority provider (e.g., NVML before DRM sysfs).
pub trait GpuProvider: Send {
    fn name(&self) -> &'static str;
    fn collect(&mut self, seen_pci_slots: &HashSet<String>) -> Vec<GpuTelemetry>;
}

pub struct GpuMonitor {
    providers: Vec<Box<dyn GpuProvider>>,
}

impl Default for GpuMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuMonitor {
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        let providers: Vec<Box<dyn GpuProvider>> = vec![
            Box::new(NvmlProvider::new()),
            Box::new(LinuxDrmProvider::new()),
        ];

        #[cfg(target_os = "windows")]
        let providers: Vec<Box<dyn GpuProvider>> = vec![Box::new(
            crate::platform::windows::WindowsGpuProvider,
        )];

        #[cfg(target_os = "android")]
        let providers: Vec<Box<dyn GpuProvider>> = vec![Box::new(
            crate::platform::android::AndroidGpuProvider,
        )];

        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "android")))]
        let providers: Vec<Box<dyn GpuProvider>> = Vec::new();

        Self { providers }
    }

    pub fn with_providers(providers: Vec<Box<dyn GpuProvider>>) -> Self {
        Self { providers }
    }

    pub fn collect(&mut self) -> Vec<GpuTelemetry> {
        #[cfg(target_os = "android")]
        {
            if self.providers.is_empty() {
                return crate::platform::android::collect_android_gpus();
            }
        }

        let mut gpus = Vec::new();
        let mut seen_pci_slots = HashSet::new();
        for provider in &mut self.providers {
            let batch = provider.collect(&seen_pci_slots);
            for gpu in batch {
                if let Some(slot) = &gpu.pci_slot {
                    seen_pci_slots.insert(slot.clone());
                }
                gpus.push(gpu);
            }
        }
        gpus
    }
}
