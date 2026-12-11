use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use crate::host::HostList;
use crate::object::This;

struct Probe {
    dir: PathBuf,
    shaders: Vec<String>,
    at: u64,
    frames: u64,
    each: u64,
    cap: u64,
    textures: bool,
    png: bool,
    buffers: bool,
    text: Mutex<Option<std::fs::File>>,
    counts: Mutex<HashMap<String, u64>>,
}

static FIRST: AtomicU64 = AtomicU64::new(u64::MAX);
static SEQ: AtomicU64 = AtomicU64::new(0);

fn probe() -> Option<&'static Probe> {
    static PROBE: OnceLock<Option<Probe>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            let dir = PathBuf::from(std::env::var_os("VICTORY_PROBE").filter(|v| !v.is_empty())?);
            let number = |name: &str, or: u64| {
                std::env::var(name)
                    .ok()
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(or)
            };
            let shaders = std::env::var("VICTORY_PROBE_SHADERS")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .map(|w| w.to_ascii_lowercase())
                .collect();
            let tex_env = std::env::var("VICTORY_PROBE_TEXTURES")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let textures = matches!(tex_env.as_str(), "1" | "true" | "yes" | "png");
            let png = tex_env == "png"
                || std::env::var("VICTORY_PROBE_PNG")
                    .ok()
                    .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
            let buffers = match std::env::var("VICTORY_PROBE_BUFFERS")
                .ok()
                .map(|v| v.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("1" | "true" | "yes") => true,
                Some("0" | "false" | "no") => false,
                _ => !textures,
            };
            let _ = std::fs::create_dir_all(&dir);
            let text = std::fs::File::create(dir.join("probe.txt")).ok();
            Some(Probe {
                dir,
                shaders,
                at: number("VICTORY_PROBE_AT", 90),
                frames: number("VICTORY_PROBE_FRAMES", 1),
                each: number("VICTORY_PROBE_EACH", 2),
                cap: number("VICTORY_PROBE_MB", 32) << 20,
                textures,
                png,
                buffers,
                text: Mutex::new(text),
                counts: Mutex::new(HashMap::new()),
            })
        })
        .as_ref()
}

pub(crate) fn textures() -> bool {
    probe().is_some_and(|p| p.textures)
}

/// Scans a shader container's bytes for an embedded shader entry/symbol name
/// (`CS_*`, `PS_*`, `VS_*`, `MS_*`, or `RadianceSpatialFilter*`).
pub(crate) fn extract_shader_name(container: &[u8]) -> Option<String> {
    const PREFIXES: &[&[u8]] = &[b"CS_", b"PS_", b"VS_", b"MS_", b"Radiance"];
    let mut best: Option<&[u8]> = None;
    for &prefix in PREFIXES {
        let mut i = 0usize;
        while i + prefix.len() <= container.len() {
            if &container[i..i + prefix.len()] == prefix {
                let prev_ident = i > 0
                    && (container[i - 1].is_ascii_alphanumeric() || container[i - 1] == b'_');
                if !prev_ident {
                    let mut end = i + prefix.len();
                    while end < container.len()
                        && (container[end].is_ascii_alphanumeric() || container[end] == b'_')
                    {
                        end += 1;
                    }
                    let cand = &container[i..end];
                    if cand.len() >= 6 && best.is_none_or(|b| cand.len() > b.len()) {
                        best = Some(cand);
                    }
                    i = end;
                    continue;
                }
            }
            i += 1;
        }
    }
    best.and_then(|b| std::str::from_utf8(b).ok()).map(str::to_owned)
}

pub(crate) fn wanted(hash: &str) -> Option<(u64, bool)> {
    let p = probe()?;
    let low = hash.to_ascii_lowercase();
    if !p.shaders.iter().any(|w| low.starts_with(w.as_str()))
        || crate::host::now_ms() < p.at * 1000
    {
        return None;
    }
    let frame = crate::frame::current();
    let first = match FIRST.compare_exchange(u64::MAX, frame + 1, Relaxed, Relaxed) {
        Ok(_) => frame + 1,
        Err(first) => first,
    };
    if frame < first || frame >= first + p.frames {
        return None;
    }
    let seq = SEQ.fetch_add(1, Relaxed);
    let mut counts = p.counts.lock().unwrap_or_else(|e| e.into_inner());
    let n = counts.entry(hash.to_owned()).or_default();
    *n += 1;
    Some((seq, *n <= p.each))
}

pub(crate) fn note(text: &str) {
    let Some(p) = probe() else {
        return;
    };
    if let Some(file) = p.text.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = writeln!(file, "{text}");
        let _ = file.flush();
    }
}

pub(crate) fn snap(list: &HostList, seq: u64, tag: &'static str, ranges: &[(u64, u64)]) {
    let (Some(p), Some(host)) = (probe(), crate::host::host()) else {
        return;
    };
    if !p.buffers {
        return;
    }
    let mut done: Vec<(u64, u64)> = Vec::new();
    for &(start, len) in ranges {
        let len = len.min(p.cap);
        if start == 0 || len == 0 || done.contains(&(start, len)) {
            continue;
        }
        done.push((start, len));
        let source = crate::um::mirror_at(start, len);
        let Some((source, offset)) = source else {
            note(&format!("{seq} {tag} {start:#x} {len:#x} no host buffer"));
            continue;
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: len,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut back: Option<ID3D12Resource> = None;
        let made = unsafe {
            host.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut back,
            )
        };
        let Some(back) = back.filter(|_| made.is_ok()) else {
            note(&format!(
                "{seq} {tag} {start:#x} {len:#x} no read-back buffer"
            ));
            continue;
        };
        let barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        unsafe {
            list.list.ResourceBarrier(&[barrier]);
            list.list.CopyBufferRegion(&back, 0, &source, offset, len);
        }
        let path = p.dir.join(format!("{seq:05}-{tag}-{start:x}-{len:x}.bin"));
        let cpu = p
            .dir
            .join(format!("{seq:05}-{tag}cpu-{start:x}-{len:x}.bin"));
        let small = len <= 1 << 16;
        list.after_gpu(move || {
            let mut data = std::ptr::null_mut();
            unsafe {
                if back.Map(0, None, Some(&mut data)).is_ok() {
                    let _ = std::fs::write(
                        &path,
                        std::slice::from_raw_parts(data.cast::<u8>(), len as usize),
                    );
                    back.Unmap(0, None);
                }
            }
            if small {
                let mut bytes = vec![0u8; len as usize];
                crate::host::read_there(start as *const u8, &mut bytes);
                let _ = std::fs::write(&cpu, &bytes);
            }
        });
    }
}

/// Optional 2D texture PNG snapshot (`VICTORY_PROBE_TEXTURES=png` or
/// `VICTORY_PROBE_PNG=1`): transitions each tracked 2D single-sample texture
/// to `COPY_SOURCE`, copies subresource `sub` to a readback buffer, restores
/// `restore_state`, and writes a normalized PNG once the GPU finishes.
pub(crate) fn snap_textures(
    list: &HostList,
    seq: u64,
    tag: &'static str,
    targets: &[(This, u8, u32, u32, u32)],
) {
    let (Some(p), Some(host)) = (probe(), crate::host::host()) else {
        return;
    };
    if !p.png {
        return;
    }
    let mut done: Vec<(usize, u32)> = Vec::new();
    for &(tracked, slot, off, sub, restore_state) in targets {
        if tracked.is_null() || done.contains(&(tracked as usize, sub)) {
            continue;
        }
        let Some(tex) = crate::resource::host_resource(tracked) else {
            continue;
        };
        // SAFETY: live host texture.
        let desc = unsafe { tex.GetDesc() };
        if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.SampleDesc.Count > 1 {
            continue;
        }
        let total_subs = u32::from(desc.MipLevels).max(1) * u32::from(desc.DepthOrArraySize).max(1);
        let sub = sub.min(total_subs.saturating_sub(1));
        done.push((tracked as usize, sub));

        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        unsafe { list.list.ResourceBarrier(&[uav]) };
        crate::list::ensure_state(list, tracked, D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32);
        let read = crate::capture::read_back_sub(&host.device, &list.list, tex, sub);
        crate::list::ensure_state(list, tracked, restore_state);
        let Some((back, footprint)) = read else {
            continue;
        };
        let f = footprint.Footprint;
        let path = p.dir.join(format!(
            "{seq:05}-{tag}-s{slot}-o{off}-sub{sub}-{}x{}-f{}.png",
            f.Width, f.Height, f.Format.0
        ));
        list.after_gpu(move || {
            let mut data = std::ptr::null_mut();
            // SAFETY: GPU completed; footprint spans mapped rows.
            unsafe {
                if back.Map(0, None, Some(&mut data)).is_ok() {
                    let pitch = f.RowPitch as usize;
                    let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * f.Height as usize);
                    crate::capture::save_texture_png_to(
                        &path,
                        f.Format.0 as u32,
                        f.Width,
                        f.Height,
                        pitch,
                        rows,
                    );
                    back.Unmap(0, None);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_embedded_shader_names_from_container_bytes() {
        let blob = b"\x00\x01DXBC...CS_SVGF_Temporal_01\x00foo\x00CS_Hi\x00";
        assert_eq!(
            extract_shader_name(blob).as_deref(),
            Some("CS_SVGF_Temporal_01")
        );
        let rad = b"junk\x00RadianceSpatialFilter_3x3\x00end";
        assert_eq!(
            extract_shader_name(rad).as_deref(),
            Some("RadianceSpatialFilter_3x3")
        );
        assert_eq!(extract_shader_name(b"no_match_here"), None);
    }
}
