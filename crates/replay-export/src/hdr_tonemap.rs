//! On-demand D3D11 HLSL HDR (`P010` BT.2020 SMPTE ST 2084 PQ) -> SDR (`BGRA8` BT.709 sRGB)
//! tone-mapper and hardware bilinear scaler.
//!
//! Compiled lazily ONLY when exporting a 10-bit HDR clip (`0 B` overhead for SDR clips and `0 B`
//! in the background recorder daemon because `d3dcompiler_47.dll` is `/DELAYLOAD`ed).
//!
//! Uses a $C^1$-smooth knee highlight roll-off (linear up to 0.75 SDR diffuse white so game HUDs
//! and midtones stay faithful, smoothly compressing 1.0..49.0 HDR specular highlights to 0.75..1.0
//! without washing out or clipping).

use std::sync::OnceLock;

use replay_capture::D3d11Context;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_COMPARISON_NEVER,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_RENDER_TARGET_VIEW_DESC, D3D11_SAMPLER_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_P010, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows_core::PCSTR;

const HDR_TONEMAP_HLSL: &str = r#"
Texture2D<float>  texY  : register(t0);
Texture2D<float2> texUV : register(t1);
SamplerState      samp  : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint vid : SV_VertexID) {
    VSOut o;
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.uv = uv;
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

float3 pq_eotf(float3 pq) {
    const float m1 = 0.1593017578125;
    const float m2 = 78.84375;
    const float c1 = 0.8359375;
    const float c2 = 18.8515625;
    const float c3 = 18.6875;
    float3 np = pow(max(pq, 0.0), 1.0 / m2);
    float3 num = max(np - c1, 0.0);
    float3 den = max(c2 - c3 * np, 1e-6);
    return pow(num / den, 1.0 / m1);
}

float3 linear_to_srgb(float3 c) {
    c = saturate(c);
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(c, 1.0 / 2.4) - 0.055;
    return lerp(lo, hi, step(0.0031308, c));
}

float4 ps_main(VSOut inp) : SV_Target {
    // 1. Sample 10-bit P010 limited-range YCbCr (top 10 bits of 16-bit UNORM)
    float y_raw = texY.Sample(samp, inp.uv);
    float2 uv_raw = texUV.Sample(samp, inp.uv);

    float y  = saturate((y_raw - (64.0 / 1023.0)) / (876.0 / 1023.0));
    float cb = (uv_raw.x - (512.0 / 1023.0)) / (896.0 / 1023.0);
    float cr = (uv_raw.y - (512.0 / 1023.0)) / (896.0 / 1023.0);

    // 2. BT.2020 NCL studio-range YCbCr -> PQ RGB
    float3 pq_rgb;
    pq_rgb.r = y + 1.4746 * cr;
    pq_rgb.g = y - 0.1645531268 * cb - 0.5713531268 * cr;
    pq_rgb.b = y + 1.8814 * cb;

    // 3. ST 2084 PQ EOTF -> linear HDR normalized to 203-nit SDR diffuse white = 1.0
    float3 lin2020 = pq_eotf(saturate(pq_rgb)) * (10000.0 / 203.0);

    // 4. ITU-R BT.2020 linear -> BT.709 linear primaries
    float3 lin709;
    lin709.r =  1.6604910 * lin2020.r - 0.5876411 * lin2020.g - 0.0728499 * lin2020.b;
    lin709.g = -0.1245505 * lin2020.r + 1.1328999 * lin2020.g - 0.0083494 * lin2020.b;
    lin709.b = -0.0181508 * lin2020.r - 0.1005789 * lin2020.g + 1.1187297 * lin2020.b;
    lin709 = max(lin709, 0.0);

    // 5. Hue-preserving C1-smooth BT.2390-style knee roll-off (linear <= 0.75, smooth to 1.0)
    float peak = max(lin709.r, max(lin709.g, lin709.b));
    if (peak > 0.75) {
        float x = peak - 0.75;
        float mapped = 0.75 + 0.25 * (x / (x + 0.25));
        lin709 *= mapped / peak;
    }

    // 6. Linear BT.709 -> sRGB BGRA8
    float3 srgb = linear_to_srgb(lin709);
    return float4(srgb, 1.0);
}
"#;

type HdrShaderBytecode = (Vec<u8>, Vec<u8>);

/// Process-wide lazily compiled HLSL shader bytecode cache (`0 B` until the first HDR export,
/// and avoids recompiling HLSL on retries or subsequent HDR clips).
static CACHED_HDR_SHADER_BYTES: OnceLock<Result<HdrShaderBytecode, String>> = OnceLock::new();

fn cached_hdr_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), String> {
    let entry = CACHED_HDR_SHADER_BYTES.get_or_init(|| {
        let vs_blob = compile_hlsl(HDR_TONEMAP_HLSL, "vs_main", "vs_5_0")?;
        let ps_blob = compile_hlsl(HDR_TONEMAP_HLSL, "ps_main", "ps_5_0")?;
        Ok((blob_bytes(&vs_blob).to_vec(), blob_bytes(&ps_blob).to_vec()))
    });
    match entry {
        Ok((vs, ps)) => Ok((vs.as_slice(), ps.as_slice())),
        Err(err) => Err(err.clone()),
    }
}

/// GPU `P010` HDR -> `BGRA8` SDR BT.709 tone-mapper & bilinear scaler.
pub struct HdrP010ToneMapper {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    p010_input: ID3D11Texture2D,
    srv_y: ID3D11ShaderResourceView,
    srv_uv: ID3D11ShaderResourceView,
    out_bgra: ID3D11Texture2D,
    out_rtv: ID3D11RenderTargetView,
    out_w: u32,
    out_h: u32,
}

impl HdrP010ToneMapper {
    pub fn new(
        d3d11: &D3d11Context,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
    ) -> Result<Self, String> {
        let dev = d3d11.device();
        let in_w = (src_w & !1).max(2);
        let in_h = (src_h & !1).max(2);
        let dst_w = (out_w & !1).max(2);
        let dst_h = (out_h & !1).max(2);

        let (vs_bytes, ps_bytes) = cached_hdr_shader_bytecode()?;

        let mut vs_opt: Option<ID3D11VertexShader> = None;
        unsafe { dev.CreateVertexShader(vs_bytes, None, Some(&mut vs_opt)) }
            .map_err(|e| format!("CreateVertexShader(hdr): {e}"))?;
        let vs = vs_opt.ok_or_else(|| "null HDR vertex shader".to_string())?;

        let mut ps_opt: Option<ID3D11PixelShader> = None;
        unsafe { dev.CreatePixelShader(ps_bytes, None, Some(&mut ps_opt)) }
            .map_err(|e| format!("CreatePixelShader(hdr): {e}"))?;
        let ps = ps_opt.ok_or_else(|| "null HDR pixel shader".to_string())?;

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut samp_opt: Option<ID3D11SamplerState> = None;
        unsafe { dev.CreateSamplerState(&samp_desc, Some(&mut samp_opt)) }
            .map_err(|e| format!("CreateSamplerState(hdr): {e}"))?;
        let sampler = samp_opt.ok_or_else(|| "null HDR sampler".to_string())?;

        // Single-slice owned P010 input surface for safe GPU CopySubresourceRegion from DXVA arrays.
        let p010_desc = D3D11_TEXTURE2D_DESC {
            Width: in_w,
            Height: in_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_P010,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut p010_opt: Option<ID3D11Texture2D> = None;
        unsafe { dev.CreateTexture2D(&p010_desc, None, Some(&mut p010_opt)) }
            .map_err(|e| format!("CreateTexture2D(P010 SRV): {e}"))?;
        let p010_input = p010_opt.ok_or_else(|| "null P010 input texture".to_string())?;

        let srv_y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R16_UNORM,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut srv_y_opt: Option<ID3D11ShaderResourceView> = None;
        unsafe {
            dev.CreateShaderResourceView(&p010_input, Some(&srv_y_desc), Some(&mut srv_y_opt))
        }
        .map_err(|e| format!("CreateShaderResourceView(P010 Y): {e}"))?;
        let srv_y = srv_y_opt.ok_or_else(|| "null P010 Y SRV".to_string())?;

        let srv_uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R16G16_UNORM,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut srv_uv_opt: Option<ID3D11ShaderResourceView> = None;
        unsafe {
            dev.CreateShaderResourceView(&p010_input, Some(&srv_uv_desc), Some(&mut srv_uv_opt))
        }
        .map_err(|e| format!("CreateShaderResourceView(P010 UV): {e}"))?;
        let srv_uv = srv_uv_opt.ok_or_else(|| "null P010 UV SRV".to_string())?;

        // Target SDR BGRA8 texture at exact `(dst_w, dst_h)`.
        let out_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_w,
            Height: dst_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut out_opt: Option<ID3D11Texture2D> = None;
        unsafe { dev.CreateTexture2D(&out_desc, None, Some(&mut out_opt)) }
            .map_err(|e| format!("CreateTexture2D(HDR->SDR out): {e}"))?;
        let out_bgra = out_opt.ok_or_else(|| "null HDR->SDR BGRA texture".to_string())?;

        let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
        unsafe {
            dev.CreateRenderTargetView(
                &out_bgra,
                None::<*const D3D11_RENDER_TARGET_VIEW_DESC>,
                Some(&mut rtv_opt),
            )
        }
        .map_err(|e| format!("CreateRenderTargetView(HDR->SDR): {e}"))?;
        let out_rtv = rtv_opt.ok_or_else(|| "null HDR->SDR RTV".to_string())?;

        Ok(Self {
            vs,
            ps,
            sampler,
            p010_input,
            srv_y,
            srv_uv,
            out_bgra,
            out_rtv,
            out_w: dst_w,
            out_h: dst_h,
        })
    }

    /// Owned single-slice `P010` surface to copy DXVA decoded slices into.
    #[must_use]
    pub const fn p010_input_texture(&self) -> &ID3D11Texture2D {
        &self.p010_input
    }

    /// Execute the single-pass GPU HDR `P010` -> SDR `BGRA8` tone-map + scale and return the
    /// rendered SDR `BGRA8` texture.
    pub fn tonemap_to_bgra(&self, d3d11: &D3d11Context) -> ID3D11Texture2D {
        let ctx = d3d11.immediate_context();
        let vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.out_w as f32,
            Height: self.out_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let rtvs = [Some(self.out_rtv.clone())];
        let srvs = [Some(self.srv_y.clone()), Some(self.srv_uv.clone())];
        let samps = [Some(self.sampler.clone())];
        let null_srvs: [Option<ID3D11ShaderResourceView>; 2] = [None, None];

        // SAFETY: All D3D11 pipeline objects belong to `d3d11.device()` and remain alive through `Draw`.
        // Explicitly reset blend, depth-stencil, rasterizer, and scissor states so shared contexts
        // can never leak alpha blending or culling from a compositor into the HDR tone-map pass.
        unsafe {
            ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
            ctx.OMSetDepthStencilState(None, 0);
            ctx.RSSetState(None);
            ctx.RSSetScissorRects(None);
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetShaderResources(0, Some(&srvs));
            ctx.PSSetSamplers(0, Some(&samps));
            ctx.RSSetViewports(Some(&[vp]));
            ctx.OMSetRenderTargets(Some(&rtvs), None);
            ctx.Draw(3, 0);
            ctx.PSSetShaderResources(0, Some(&null_srvs));
            ctx.OMSetRenderTargets(None, None);
        }
        self.out_bgra.clone()
    }
}

fn compile_hlsl(source: &str, entry: &str, target: &str) -> Result<ID3DBlob, String> {
    let entry_z = format!("{entry}\0");
    let target_z = format!("{target}\0");
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let res = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            PCSTR(entry_z.as_ptr()),
            PCSTR(target_z.as_ptr()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(err) = res {
        let msg = errors
            .as_ref()
            .map(|b| String::from_utf8_lossy(blob_bytes(b)).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| err.to_string());
        return Err(format!("D3DCompile({entry}): {msg}"));
    }
    code.ok_or_else(|| format!("D3DCompile({entry}) returned null blob"))
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe {
        let ptr = blob.GetBufferPointer().cast::<u8>();
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(ptr, len)
        }
    }
}
