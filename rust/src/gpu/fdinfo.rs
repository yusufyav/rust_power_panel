use crate::types::MediaInfo;
use std::collections::HashMap;
use std::fs;
use std::time::Instant;

fn parse_fdinfo_ns(line: &str) -> u64 {
    line.split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

pub(crate) struct FdInfoTracker {
    pub(crate) prev: HashMap<u64, (u64, u64, u64, Instant)>, // (dec_ns, enc_ns, gfx_ns, time)
    pub(crate) pdev: String,
    pub(crate) vcn_instances: u32,
}

impl FdInfoTracker {
    pub(crate) fn new(pdev: String, vcn_instances: u32) -> Self {
        Self {
            prev: HashMap::new(),
            pdev,
            vcn_instances,
        }
    }

    pub(crate) fn sample(&mut self) -> MediaInfo {
        let now = Instant::now();
        let mut current: HashMap<u64, (String, u64, u64, u64, u32, u32)> = HashMap::new();

        let Ok(proc_dir) = fs::read_dir("/proc") else {
            return MediaInfo::default();
        };

        for entry in proc_dir.flatten() {
            let fname = entry.file_name();
            let pid_str = fname.to_string_lossy();
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };

            let fd_path = format!("/proc/{}/fd", pid);
            let Ok(fd_dir) = fs::read_dir(&fd_path) else {
                continue;
            };

            let mut proc_name = String::new();

            for fd_entry in fd_dir.flatten() {
                let fd_num = fd_entry.file_name();
                let fdinfo_path = format!("/proc/{}/fdinfo/{}", pid, fd_num.to_string_lossy());
                let Ok(content) = fs::read_to_string(&fdinfo_path) else {
                    continue;
                };

                if !content.contains("amdgpu") {
                    continue;
                }
                if !self.pdev.is_empty() && !content.contains(&self.pdev) {
                    continue;
                }

                let mut client_id = None;
                let mut fd_dec: u64 = 0;
                let mut fd_enc: u64 = 0;
                let mut fd_gfx: u64 = 0;
                let mut cap_dec: u32 = 0;
                let mut cap_enc: u32 = 0;

                for line in content.lines() {
                    if line.starts_with("drm-client-id:") {
                        client_id = Some(parse_fdinfo_ns(line));
                    } else if line.starts_with("drm-engine-dec:") {
                        fd_dec = fd_dec.max(parse_fdinfo_ns(line));
                    } else if line.starts_with("drm-engine-enc:") {
                        fd_enc = fd_enc.max(parse_fdinfo_ns(line));
                    } else if line.starts_with("drm-engine-gfx:") {
                        fd_gfx = fd_gfx.max(parse_fdinfo_ns(line));
                    } else if line.starts_with("drm-engine-capacity-dec:") {
                        cap_dec = parse_fdinfo_ns(line) as u32;
                    } else if line.starts_with("drm-engine-capacity-enc:") {
                        cap_enc = parse_fdinfo_ns(line) as u32;
                    }
                }

                let cid = client_id.unwrap_or(pid as u64);
                let final_cap_dec = if cap_dec > 0 {
                    cap_dec
                } else {
                    self.vcn_instances
                };
                let final_cap_enc = if cap_enc > 0 {
                    cap_enc
                } else {
                    self.vcn_instances
                };

                current
                    .entry(cid)
                    .and_modify(|e| {
                        e.1 = e.1.max(fd_dec);
                        e.2 = e.2.max(fd_enc);
                        e.3 = e.3.max(fd_gfx);
                    })
                    .or_insert_with(|| {
                        if proc_name.is_empty() {
                            proc_name = fs::read_to_string(format!("/proc/{}/comm", pid))
                                .unwrap_or_default()
                                .trim()
                                .to_string();
                        }
                        (
                            proc_name.clone(),
                            fd_dec,
                            fd_enc,
                            fd_gfx,
                            final_cap_dec,
                            final_cap_enc,
                        )
                    });
            }
        }

        let mut media_list: Vec<(String, u32, u32, u32)> = Vec::new();

        for (cid, (name, dec_ns, enc_ns, gfx_ns, cap_dec, cap_enc)) in &current {
            if let Some(&(prev_dec, prev_enc, prev_gfx, prev_t)) = self.prev.get(cid) {
                let elapsed = now.duration_since(prev_t).as_nanos() as u64;
                if elapsed == 0 {
                    continue;
                }

                let dec_d = dec_ns.saturating_sub(prev_dec);
                let enc_d = enc_ns.saturating_sub(prev_enc);
                let gfx_d = gfx_ns.saturating_sub(prev_gfx);

                let dec_p = (((dec_d as f64 / elapsed as f64) * 100.0) as u32) / cap_dec;
                let enc_p = (((enc_d as f64 / elapsed as f64) * 100.0) as u32) / cap_enc;
                let gfx_p = ((gfx_d as f64 / elapsed as f64) * 100.0) as u32;

                if dec_p > 0 || enc_p > 0 || gfx_p > 0 {
                    media_list.push((name.clone(), dec_p, enc_p, gfx_p));
                }
            }
        }

        self.prev.clear();
        for (cid, (_, dec_ns, enc_ns, gfx_ns, _, _)) in &current {
            self.prev.insert(*cid, (*dec_ns, *enc_ns, *gfx_ns, now));
        }

        media_list.sort_by_key(|b| std::cmp::Reverse(b.1 + b.2 + b.3));

        MediaInfo {
            media_procs: media_list,
        }
    }
}

/// Bir DRM istemcisinin Intel motor sayaçları.
/// i915: `drm-engine-<sınıf>` (ns, payda = geçen süre).
/// xe:   `drm-cycles-<sınıf>` / `drm-total-cycles-<sınıf>` (payda = toplam çevrim),
///       `drm-engine-capacity-<sınıf>` ile normalize edilir.
#[derive(Clone, Copy, Default)]
struct IntelEngineCounters {
    video: u64,
    video_total: Option<u64>,
    video_cap: u64,
    render: u64,
    render_total: Option<u64>,
    render_cap: u64,
}

impl IntelEngineCounters {
    fn merge_max(&mut self, other: &Self) {
        self.video = self.video.max(other.video);
        self.render = self.render.max(other.render);
        self.video_total = self.video_total.max(other.video_total);
        self.render_total = self.render_total.max(other.render_total);
        self.video_cap = self.video_cap.max(other.video_cap);
        self.render_cap = self.render_cap.max(other.render_cap);
    }
}

fn intel_engine_percent(
    busy: u64,
    prev_busy: u64,
    total: Option<u64>,
    prev_total: Option<u64>,
    cap: u64,
    elapsed_ns: u64,
) -> u32 {
    let busy_d = busy.saturating_sub(prev_busy);
    let denom = match (total, prev_total) {
        (Some(t), Some(pt)) => t.saturating_sub(pt),
        _ => elapsed_ns,
    };
    if denom == 0 {
        return 0;
    }
    ((busy_d as f64 / denom as f64) * 100.0 / cap.max(1) as f64) as u32
}

pub(crate) struct IntelFdInfoTracker {
    prev: HashMap<u64, (IntelEngineCounters, Instant)>,
    pdev: String,
}

impl IntelFdInfoTracker {
    pub(crate) fn new(pdev: String) -> Self {
        Self {
            prev: HashMap::new(),
            pdev,
        }
    }

    pub(crate) fn sample(&mut self) -> MediaInfo {
        let now = Instant::now();
        let mut current: HashMap<u64, (String, IntelEngineCounters)> = HashMap::new();

        let Ok(proc_dir) = fs::read_dir("/proc") else {
            return MediaInfo::default();
        };

        for entry in proc_dir.flatten() {
            let fname = entry.file_name();
            let pid_str = fname.to_string_lossy();
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };

            let fd_path = format!("/proc/{}/fd", pid);
            let Ok(fd_dir) = fs::read_dir(&fd_path) else {
                continue;
            };

            let mut proc_name = String::new();

            for fd_entry in fd_dir.flatten() {
                let fd_num = fd_entry.file_name();
                let fdinfo_path = format!("/proc/{}/fdinfo/{}", pid, fd_num.to_string_lossy());
                let Ok(content) = fs::read_to_string(&fdinfo_path) else {
                    continue;
                };

                let mut driver = "";
                let mut fd_pdev = "";
                let mut client_id = None;
                let mut c = IntelEngineCounters::default();

                for line in content.lines() {
                    let Some((key, value)) = line.split_once(':') else {
                        continue;
                    };
                    let value = value.trim();
                    let num = || parse_fdinfo_ns(line);
                    match key {
                        "drm-driver" => driver = value,
                        "drm-pdev" => fd_pdev = value,
                        "drm-client-id" => client_id = Some(num()),
                        // i915
                        "drm-engine-video" => c.video = c.video.max(num()),
                        "drm-engine-render" => c.render = c.render.max(num()),
                        // xe
                        "drm-cycles-vcs" => c.video = c.video.max(num()),
                        "drm-total-cycles-vcs" => c.video_total = Some(num()),
                        "drm-engine-capacity-vcs" => c.video_cap = num(),
                        "drm-cycles-rcs" => c.render = c.render.max(num()),
                        "drm-total-cycles-rcs" => c.render_total = Some(num()),
                        "drm-engine-capacity-rcs" => c.render_cap = num(),
                        _ => {}
                    }
                }

                if !matches!(driver, "i915" | "xe") {
                    continue;
                }
                // Birden fazla Intel GPU varsa yalnız seçilen kartın istemcileri.
                if !self.pdev.is_empty() && !fd_pdev.eq_ignore_ascii_case(&self.pdev) {
                    continue;
                }
                if c.video == 0 && c.render == 0 {
                    continue;
                }

                let cid = client_id.unwrap_or(pid as u64);

                current
                    .entry(cid)
                    .and_modify(|e| e.1.merge_max(&c))
                    .or_insert_with(|| {
                        if proc_name.is_empty() {
                            proc_name = fs::read_to_string(format!("/proc/{}/comm", pid))
                                .unwrap_or_default()
                                .trim()
                                .to_string();
                        }
                        (proc_name.clone(), c)
                    });
            }
        }

        let mut media_list: Vec<(String, u32, u32, u32)> = Vec::new();

        for (cid, (name, c)) in &current {
            if let Some((p, prev_t)) = self.prev.get(cid) {
                let elapsed = now.duration_since(*prev_t).as_nanos() as u64;
                if elapsed == 0 {
                    continue;
                }

                let video_p = intel_engine_percent(
                    c.video,
                    p.video,
                    c.video_total,
                    p.video_total,
                    c.video_cap,
                    elapsed,
                );
                let render_p = intel_engine_percent(
                    c.render,
                    p.render,
                    c.render_total,
                    p.render_total,
                    c.render_cap,
                    elapsed,
                );

                if video_p > 0 || render_p > 0 {
                    media_list.push((name.clone(), video_p, 0, render_p));
                }
            }
        }

        self.prev.clear();
        for (cid, (_, c)) in &current {
            self.prev.insert(*cid, (*c, now));
        }

        media_list.sort_by_key(|b| std::cmp::Reverse(b.1));

        MediaInfo {
            media_procs: media_list,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::intel_engine_percent;

    #[test]
    fn i915_uses_elapsed_ns() {
        // 50 ms meşgul / 100 ms geçen
        assert_eq!(
            intel_engine_percent(150_000_000, 100_000_000, None, None, 0, 100_000_000),
            50
        );
    }

    #[test]
    fn xe_uses_total_cycles_and_capacity() {
        // Δcycles 1000 / Δtotal 1000 → %100, 2 motor kapasitesi → %50
        assert_eq!(
            intel_engine_percent(2000, 1000, Some(6000), Some(5000), 2, 1),
            50
        );
    }
}
