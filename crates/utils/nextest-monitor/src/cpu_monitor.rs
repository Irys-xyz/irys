//! Platform-specific CPU monitoring.

#[cfg(target_os = "linux")]
mod platform {
    use std::fs;
    use std::time::Instant;

    /// Get CPU time (user + system) in ticks for a process (includes all threads)
    fn get_process_cpu_ticks(pid: u32) -> Option<u64> {
        let stat_path = format!("/proc/{}/stat", pid);
        let content = fs::read_to_string(&stat_path).ok()?;

        // Find the end of comm field (it's in parentheses and may contain spaces)
        let comm_end = content.rfind(')')?;
        let after_comm = &content[comm_end + 2..];
        // utime is field index 11, stime is field index 12
        let mut iter = after_comm.split_whitespace();
        let utime: u64 = iter.nth(11)?.parse().ok()?;
        let stime: u64 = iter.next()?.parse().ok()?;
        Some(utime + stime)
    }

    /// Get clock ticks per second (falls back to 100 if sysconf fails).
    fn get_clk_tck() -> u64 {
        match nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK) {
            Ok(Some(n)) if n >= 1 => n as u64,
            _ => 100,
        }
    }

    pub struct CpuMonitor {
        pid: u32,
        last_cpu_ticks: u64,
        last_check: Instant,
        clk_tck: u64,
    }

    impl CpuMonitor {
        pub fn new(pid: u32) -> Self {
            let clk_tck = get_clk_tck();
            let initial_ticks = get_process_cpu_ticks(pid).unwrap_or(0);
            Self {
                pid,
                last_cpu_ticks: initial_ticks,
                last_check: Instant::now(),
                clk_tck,
            }
        }

        /// Sample current CPU usage, returns cpu_threads (e.g., 2.5 = 250% CPU)
        pub fn sample(&mut self) -> f64 {
            let now = Instant::now();
            let elapsed = now.duration_since(self.last_check);

            let current_ticks = get_process_cpu_ticks(self.pid).unwrap_or(self.last_cpu_ticks);
            let tick_delta = current_ticks.saturating_sub(self.last_cpu_ticks);

            let elapsed_secs = elapsed.as_secs_f64();
            let cpu_threads = if elapsed_secs > 0.0 {
                (tick_delta as f64 / self.clk_tck as f64) / elapsed_secs
            } else {
                0.0
            };

            self.last_cpu_ticks = current_ticks;
            self.last_check = now;

            cpu_threads
        }
    }

    /// Busy and total ticks summed over all host cores, from the aggregate `cpu`
    /// line of /proc/stat: `cpu user nice system idle iowait irq softirq steal ...`.
    /// Idle and iowait count as not busy. The guest columns are skipped: the kernel
    /// already counts guest time in `user` and `nice`.
    fn parse_host_cpu_ticks(line: &str) -> Option<(u64, u64)> {
        let mut fields = line.split_whitespace();
        if fields.next()? != "cpu" {
            return None;
        }
        let values = fields
            .take(8)
            .map(|f| f.parse::<u64>().ok())
            .collect::<Option<Vec<u64>>>()?;
        let not_busy = values.get(3)? + values.get(4)?;
        let total: u64 = values.iter().sum();
        Some((total.saturating_sub(not_busy), total))
    }

    fn get_host_cpu_ticks() -> Option<(u64, u64)> {
        let content = fs::read_to_string("/proc/stat").ok()?;
        parse_host_cpu_ticks(content.lines().next()?)
    }

    /// Samples how busy the whole host is, across all cores.
    pub struct HostCpuMonitor {
        last_ticks: Option<(u64, u64)>,
    }

    impl Default for HostCpuMonitor {
        fn default() -> Self {
            Self::new()
        }
    }

    impl HostCpuMonitor {
        pub fn new() -> Self {
            Self {
                last_ticks: get_host_cpu_ticks(),
            }
        }

        /// Busy fraction of all host cores since the last sample (0.0 to 1.0).
        /// `None` when /proc/stat cannot be read or no tick elapsed.
        pub fn sample(&mut self) -> Option<f64> {
            let current = get_host_cpu_ticks();
            let (last_busy, last_total) = std::mem::replace(&mut self.last_ticks, current)?;
            let (busy, total) = current?;
            let total_delta = total.saturating_sub(last_total);
            // Aggregate idle can move backward (e.g. CPU hotplug): keep the fraction in range.
            (total_delta > 0)
                .then(|| (busy.saturating_sub(last_busy) as f64 / total_delta as f64).min(1.0))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parse_host_cpu_ticks_counts_idle_and_iowait_as_not_busy() {
            // user nice system idle iowait irq softirq steal guest guest_nice
            let line = "cpu  100 10 50 800 20 5 5 10 7 3";
            assert_eq!(parse_host_cpu_ticks(line), Some((180, 1000)));
        }

        #[test]
        fn parse_host_cpu_ticks_rejects_per_core_and_short_lines() {
            assert_eq!(parse_host_cpu_ticks("cpu0 1 2 3 4 5 6 7 8"), None);
            assert_eq!(parse_host_cpu_ticks("cpu 1 2 3"), None);
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::process::Command;

    pub struct CpuMonitor {
        pid: u32,
    }

    impl CpuMonitor {
        pub fn new(pid: u32) -> Self {
            Self { pid }
        }

        /// Sample current CPU usage using ps command
        pub fn sample(&mut self) -> f64 {
            if let Ok(output) = Command::new("ps")
                .args(["-p", &self.pid.to_string(), "-o", "%cpu="])
                .output()
            {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Ok(cpu) = stdout.trim().parse::<f64>() {
                    return cpu / 100.0;
                }
            }
            0.0
        }
    }

    /// Host-wide CPU sampling is Linux only; other platforms report no host data.
    pub struct HostCpuMonitor;

    impl Default for HostCpuMonitor {
        fn default() -> Self {
            Self::new()
        }
    }

    impl HostCpuMonitor {
        pub fn new() -> Self {
            Self
        }

        pub fn sample(&mut self) -> Option<f64> {
            None
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    pub struct CpuMonitor {
        _pid: u32,
    }

    impl CpuMonitor {
        pub fn new(pid: u32) -> Self {
            Self { _pid: pid }
        }

        pub fn sample(&mut self) -> f64 {
            0.0
        }
    }

    /// Host-wide CPU sampling is Linux only; other platforms report no host data.
    pub struct HostCpuMonitor;

    impl Default for HostCpuMonitor {
        fn default() -> Self {
            Self::new()
        }
    }

    impl HostCpuMonitor {
        pub fn new() -> Self {
            Self
        }

        pub fn sample(&mut self) -> Option<f64> {
            None
        }
    }
}

pub use platform::{CpuMonitor, HostCpuMonitor};
