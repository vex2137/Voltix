//! Linux trait adapters implementing `SystemCollector`, `ProcessCollector`,
//! and `SensorProvider` over `/proc`, `/sys/class/hwmon`, `/sys/class/drm`,
//! NVML, and `voltixd` IPC.

use std::time::Instant;

use crate::models::telemetry::{
    CpuTelemetry, MemoryTelemetry, StorageDeviceTelemetry, SystemInfo,
};
use crate::monitoring::cpu::CpuMonitor;
use crate::monitoring::disk::DiskMonitor;
use crate::monitoring::extended::{ExtendedMonitor, Sensor};
use crate::monitoring::memory::MemoryMonitor;
use crate::monitoring::processes::{
    kill_process, set_process_nice, terminate_process, Process, ProcessActionError, ProcessKey,
    ProcessMonitor,
};
use crate::monitoring::system::SystemMonitor;
use crate::platform::{ProcessCollector, SensorProvider, SystemCollector};

pub struct LinuxSystemCollector {
    system: SystemMonitor,
    cpu: CpuMonitor,
    memory: MemoryMonitor,
    disk: DiskMonitor,
}

impl Default for LinuxSystemCollector {
    fn default() -> Self {
        Self {
            system: SystemMonitor::new(),
            cpu: CpuMonitor::new(),
            memory: MemoryMonitor::new(),
            disk: DiskMonitor::new(),
        }
    }
}

impl SystemCollector for LinuxSystemCollector {
    fn collect_system(&mut self) -> SystemInfo {
        self.system.collect()
    }

    fn collect_cpu(&mut self) -> CpuTelemetry {
        self.cpu.collect()
    }

    fn collect_memory(&mut self) -> MemoryTelemetry {
        self.memory.collect()
    }

    fn collect_storage(&mut self) -> Vec<StorageDeviceTelemetry> {
        self.disk.collect()
    }
}

#[derive(Default)]
pub struct LinuxProcessCollector {
    monitor: ProcessMonitor,
}

impl ProcessCollector for LinuxProcessCollector {
    fn sample_processes(&mut self, selected: Option<ProcessKey>) -> Vec<Process> {
        let sample = self.monitor.sample(Instant::now(), selected);
        (*sample.rows).clone()
    }

    fn terminate(&self, key: ProcessKey) -> Result<(), ProcessActionError> {
        terminate_process(key)
    }

    fn kill(&self, key: ProcessKey) -> Result<(), ProcessActionError> {
        kill_process(key)
    }

    fn set_nice(&self, key: ProcessKey, nice: i32) -> Result<(), ProcessActionError> {
        set_process_nice(key, nice)
    }
}

#[derive(Default)]
pub struct LinuxSensorProvider {
    extended: ExtendedMonitor,
}

impl SensorProvider for LinuxSensorProvider {
    fn collect_sensors(&mut self) -> Vec<Sensor> {
        self.extended.collect(false, None).sensors
    }
}
