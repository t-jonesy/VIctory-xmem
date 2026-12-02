//! Black bars around the presented frame when the window is not its shape.
//!
//! The title draws a 16:9 frame. With `VICTORY_FULLSCREEN=1` the window
//! covers the screen, which on an ultrawide (21:9, 32:9) or 16:10 monitor is
//! another shape. The swap chain is then made the window's size and the frame
//! is drawn into the largest rectangle of its own shape at the window's
//! centre, the rest cleared to black (pillarbox at the sides, letterbox above
//! and below). Without this the swap chain is the frame's size and what fills
//! the rest of the window is up to the presentation layer (on some, the frame
//! sits in the top left corner).
//!
//! Off by default (the window-sized swap chain takes more video memory):
//! `VICTORY_PILLARBOX=1` with `VICTORY_FULLSCREEN=1` turns it on.

use std::collections::HashMap;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, s};

use crate::host::Host;

const SOURCE: &str = r#"
#define RS "DescriptorTable(SRV(t0, numDescriptors=1), visibility=SHADER_VISIBILITY_PIXEL), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
Texture2D<float4> frame : register(t0);
SamplerState smooth_ : register(s0);
struct V { float4 at : SV_Position; float2 uv : TEXCOORD0; };
[RootSignature(RS)]
V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.at = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}
[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    return frame.SampleLevel(smooth_, v.uv, 0);
}
"#;

/// Whether the frame is fitted into a window of another shape: with
/// `VICTORY_FULLSCREEN=1` and `VICTORY_PILLARBOX=1`.
pub(crate) fn enabled() -> bool {
    !GAVE_UP.load(std::sync::atomic::Ordering::Relaxed) && configured()
}

static GAVE_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// No more bars this run: drawing them failed.
pub(crate) fn give_up() {
    GAVE_UP.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn configured() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let set = |name: &str, value: &str| std::env::var_os(name).is_some_and(|v| v == value);
        let on = set("VICTORY_FULLSCREEN", "1") && set("VICTORY_PILLARBOX", "1");
        if on {
            tracing::info!("frames are fitted to the window with black bars (VICTORY_PILLARBOX=1)");
        }
        on
    })
}

/// The largest rectangle with `frame`'s proportions that fits in `window`,
/// centred: `(left, top, width, height)` in whole pixels.
pub(crate) fn fit(frame: (u32, u32), window: (u32, u32)) -> (u32, u32, u32, u32) {
    let ((fw, fh), (ww, wh)) = (
        (u64::from(frame.0), u64::from(frame.1)),
        (u64::from(window.0), u64::from(window.1)),
    );
    if fw == 0 || fh == 0 || ww == 0 || wh == 0 {
        return (0, 0, window.0, window.1);
    }
    // Compare ww/wh with fw/fh without rounding.
    let (w, h) = if ww * fh > wh * fw {
        // Wider than the frame: bars at the sides.
        ((wh * fw + fh / 2) / fh, wh)
    } else {
        // Taller (or the same shape): bars above and below.
        (ww, (ww * fh + fw / 2) / fw)
    };
    let (w, h) = (w.clamp(1, ww), h.clamp(1, wh));
    (
        ((ww - w) / 2) as u32,
        ((wh - h) / 2) as u32,
        w as u32,
        h as u32,
    )
}

/// The formats a frame of `desc` is read and written in: a view of the
/// texture, and a render-target view of a back buffer in `back` (the swap
/// chain's format) that stores what is read unchanged. `None` if the frame
/// cannot be drawn so (then it is copied, without bars).
pub(crate) fn formats(
    desc: &D3D12_RESOURCE_DESC,
    back: DXGI_FORMAT,
) -> Option<(DXGI_FORMAT, DXGI_FORMAT)> {
    let view = crate::compose::view(desc)?;
    // An sRGB frame is decoded when read, so it is encoded again when written.
    let target = match (view, back) {
        (DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R8G8B8A8_UNORM) => {
            DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        }
        (DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_B8G8R8A8_UNORM) => {
            DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        }
        (DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM)
        | (DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM)
        | (DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM)
        | (DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16B16A16_FLOAT) => back,
        _ => return None,
    };
    Some((view, target))
}

pub(crate) struct Scaler {
    root: ID3D12RootSignature,
    vs: ID3DBlob,
    ps: ID3DBlob,
    /// A pipeline for each render-target format.
    pipelines: HashMap<i32, ID3D12PipelineState>,
    /// A view of the frame for each presenter list slot, as in
    /// [`crate::compose::Composer`]: a slot's view is only made again once
    /// the present that read it has finished.
    views: Vec<ID3D12DescriptorHeap>,
}
// SAFETY: D3D12 objects are free-threaded; the blobs are only read.
unsafe impl Send for Scaler {}
// SAFETY: as above.
unsafe impl Sync for Scaler {}

fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; the out pointer is
    // ours.
    unsafe {
        D3DCompile(
            SOURCE.as_ptr().cast(),
            SOURCE.len(),
            s!("pillarbox"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            None,
        )?;
    }
    code.ok_or_else(windows::core::Error::empty)
}

fn bytes(b: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob's own bytes, alive as long as it is.
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()) }
}

impl Scaler {
    pub(crate) fn new(host: &Host) -> windows::core::Result<Self> {
        let vs = compile(s!("vs"), s!("vs_5_1"))?;
        let ps = compile(s!("ps"), s!("ps_5_1"))?;
        // SAFETY: a root signature serialized in the shader.
        let root = unsafe { host.device.CreateRootSignature(0, bytes(&vs))? };
        Ok(Scaler {
            root,
            vs,
            ps,
            pipelines: HashMap::new(),
            views: Vec::new(),
        })
    }

    fn pipeline(
        &mut self,
        host: &Host,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<ID3D12PipelineState> {
        if let Some(pso) = self.pipelines.get(&format.0) {
            return Ok(pso.clone());
        }
        let code = |b: &ID3DBlob| D3D12_SHADER_BYTECODE {
            // SAFETY: the blob outlives the pipeline's creation.
            pShaderBytecode: unsafe { b.GetBufferPointer() },
            // SAFETY: as above.
            BytecodeLength: unsafe { b.GetBufferSize() },
        };
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer, valid through the call.
            pRootSignature: unsafe { std::mem::transmute_copy(&self.root) },
            VS: code(&self.vs),
            PS: code(&self.ps),
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        desc.RTVFormats[0] = format;
        desc.BlendState.RenderTarget[0].RenderTargetWriteMask =
            D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
        // SAFETY: a complete description.
        let pso: ID3D12PipelineState = unsafe { host.device.CreateGraphicsPipelineState(&desc)? };
        self.pipelines.insert(format.0, pso.clone());
        Ok(pso)
    }

    /// Records, on `list`, `frame` (readable by pixel shaders, viewed as
    /// `view`) drawn into the centre of `back` (a render target of
    /// `back_size`, written as `target`) at its own proportions, with black
    /// around it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        host: &Host,
        slot: usize,
        list: &ID3D12GraphicsCommandList,
        (frame, view): (&ID3D12Resource, DXGI_FORMAT),
        frame_size: (u32, u32),
        (back, target): (&ID3D12Resource, DXGI_FORMAT),
        back_size: (u32, u32),
    ) -> windows::core::Result<()> {
        let pso = self.pipeline(host, target)?;
        while self.views.len() <= slot {
            // SAFETY: plain object creation.
            let heap = unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })?
            };
            self.views.push(heap);
        }
        let views = &self.views[slot];
        let (left, top, width, height) = fit(frame_size, back_size);
        // SAFETY: an open list; the slot's view is not read by a present in
        // flight; live textures.
        unsafe {
            host.device.CreateShaderResourceView(
                Some(frame),
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: view,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV {
                            MipLevels: 1,
                            ..Default::default()
                        },
                    },
                }),
                views.GetCPUDescriptorHandleForHeapStart(),
            );
            let rtv = host.rtv(
                Some(back),
                Some(&D3D12_RENDER_TARGET_VIEW_DESC {
                    Format: target,
                    ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                }),
            );
            list.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0], None);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(&pso);
            list.SetGraphicsRootDescriptorTable(0, views.GetGPUDescriptorHandleForHeapStart());
            list.IASetPrimitiveTopology(
                windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            );
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: left as f32,
                TopLeftY: top as f32,
                Width: width as f32,
                Height: height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.RSSetScissorRects(&[RECT {
                left: left as i32,
                top: top as i32,
                right: (left + width) as i32,
                bottom: (top + height) as i32,
            }]);
            list.DrawInstanced(3, 1, 0, 0);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn bars_at_the_sides_of_a_wider_window() {
        assert_eq!(fit((3840, 2160), (3440, 1440)), (440, 0, 2560, 1440));
        assert_eq!(fit((2560, 1440), (5120, 1440)), (1280, 0, 2560, 1440));
        assert_eq!(fit((1920, 1080), (2560, 1080)), (320, 0, 1920, 1080));
    }

    #[test]
    fn bars_above_and_below_in_a_taller_window() {
        assert_eq!(fit((3840, 2160), (1920, 1200)), (0, 60, 1920, 1080));
        assert_eq!(fit((3840, 2160), (2560, 1600)), (0, 80, 2560, 1440));
    }

    #[test]
    fn same_shape_fills_the_window() {
        assert_eq!(fit((3840, 2160), (2560, 1440)), (0, 0, 2560, 1440));
        assert_eq!(fit((1920, 1080), (3840, 2160)), (0, 0, 3840, 2160));
    }

    #[test]
    fn degenerate_sizes_fill_the_window() {
        assert_eq!(fit((0, 0), (100, 50)), (0, 0, 100, 50));
        assert_eq!(fit((16, 9), (1, 1)), (0, 0, 1, 1));
    }
}
