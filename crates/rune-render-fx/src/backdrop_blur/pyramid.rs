//! Texture lifetime and view bindings for the pooled dual-filter pyramid.
use super::{BackdropBlur, MIPS, NEXT_PYRAMID_GEN, Pyramid, plan};

impl BackdropBlur {
    /// Makes the pyramid's level 0 fit `need` texels (in `STEP`s), shrinking back to `need` when
    /// `have` exceeds four times `need`'s area (matching `Renderer::backdrop_frame`).
    #[inline]
    pub(super) fn ensure_pyramid(
        &mut self,
        device: &rune_gpu::Device,
        need: [u32; 2],
        cap: [u32; 2],
        reuse_down: bool,
    ) {
        let have = self.pyramid.as_ref().map(|p| p.size);
        let size = plan::pyramid_target_size(have, need, cap);
        if self
            .pyramid
            .as_ref()
            .is_some_and(|p| p.size == size && p.reuse_down == reuse_down)
        {
            return;
        }
        self.rebuild_pyramid_cold(device, size, reuse_down);
    }

    #[cold]
    #[inline(never)]
    pub(super) fn rebuild_pyramid_cold(
        &mut self,
        device: &rune_gpu::Device,
        size: [u32; 2],
        reuse_down: bool,
    ) {
        let chain = |label, size: [u32; 2], mips: u32| {
            rune_staging::OwnedTexture::from(device.create_texture(&rune_gpu::TextureDescriptor {
                label: Some(label),
                size: rune_gpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: mips,
                sample_count: 1,
                dimension: rune_gpu::TextureDimension::D2,
                format: self.warmed.format,
                usage: rune_gpu::TextureUsages::RENDER_ATTACHMENT
                    | rune_gpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            }))
        };
        let view = |t: &rune_staging::OwnedTexture, level| {
            t.create_view(&rune_gpu::TextureViewDescriptor {
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            })
        };
        let _down_texture = chain("backdrop blur down", size, MIPS);
        let down: Box<[_]> = (0..MIPS).map(|m| view(&_down_texture, m)).collect();
        let first = u32::from(reuse_down);
        let _up_texture = chain(
            "backdrop blur up",
            size.map(|v| v >> first),
            MIPS - 1 - first,
        );
        let up: Box<[_]> = (0..MIPS - 1)
            .map(|m| {
                if m < first {
                    down[0].clone()
                } else {
                    view(&_up_texture, m - first)
                }
            })
            .collect();
        let m = down.len();
        let down_binds = (1..m)
            .map(|k| self.level_bind(device, &down[k - 1], &self.dummy))
            .collect();
        let up_binds = (0..m.saturating_sub(1))
            .map(|k| {
                // With levels >= 2 the last tent pass has weight 1. Bind a distinct
                // texture for its unused fine input, never its attachment.
                let fine = if reuse_down && k == 0 {
                    &self.dummy
                } else {
                    &down[k]
                };
                (
                    self.level_bind(device, &down[k + 1], fine),
                    (k + 2 < m).then(|| self.level_bind(device, &up[k + 1], fine)),
                )
            })
            .collect();
        let result_bind = |label, view| {
            device.create_bind_group(&rune_gpu::BindGroupDescriptor {
                label: Some(label),
                layout: &self.warmed.result_layout,
                entries: &[
                    rune_gpu::BindGroupEntry {
                        binding: 0,
                        resource: rune_gpu::BindingResource::TextureView(view),
                    },
                    rune_gpu::BindGroupEntry {
                        binding: 1,
                        resource: rune_gpu::BindingResource::Sampler(&self.warmed.sampler),
                    },
                    rune_gpu::BindGroupEntry {
                        binding: 2,
                        resource: self.levels_binding(),
                    },
                ],
            })
        };
        let result = result_bind("backdrop blur result", &up[0]);
        let mask = result_bind("backdrop blur mask", &self.white_view);
        let generation = NEXT_PYRAMID_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(f) = &mut self.filter {
            f.drop_result();
        }
        self.pyramid = Some(Pyramid {
            generation,
            size,
            _down_texture,
            _up_texture,
            reuse_down,
            down,
            up,
            down_binds,
            up_binds,
            result,
            mask,
            encode_sync: std::sync::Arc::new(crate::layers::encode::TargetEncodeSync::default()),
            encoded: std::sync::Mutex::new(None),
        });
    }
}
