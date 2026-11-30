use super::{PrimitiveRasterSnap, Window, retain_first_window_cleanup_panic};
use crate::{
    App, AtlasTile, Bounds, Corners, ImageTexture, Pixels, PolychromeSprite, Scene, Subscription,
};
use smallvec::SmallVec;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

pub(super) type ImagePresentationObserver =
    Box<dyn FnMut(ImagePresentation, Option<u64>, &SubmittedImages, &mut Window, &mut App) -> bool>;

pub(super) type SubmittedImages = SmallVec<[(AtlasTile, u32); 1]>;

pub(super) fn submitted_images(scene: &Scene) -> SubmittedImages {
    scene
        .polychrome_sprites
        .iter()
        .filter(|sprite| sprite.pad & ImageTexture::IMPORTED_SHADER_FLAG != 0)
        .map(|sprite| (sprite.tile, sprite.pad))
        .collect()
}

/// The successful window submission that sampled an imported image.
#[derive(Clone, Copy, Debug)]
pub struct ImagePresentation {
    /// The accepted scene revision sampled by the renderer.
    pub frame_revision: u64,
    /// The window's submission count at this presentation.
    pub submission_count: u64,
    /// Time staging the deferred submission outside the draw and renderer calls.
    #[cfg(feature = "profiler")]
    pub deferred_preparation: std::time::Duration,
}

impl Window {
    /// Observes the first successful renderer submission of this image after registration.
    ///
    /// Register after updating the backing or importing the image, then request presentation.
    /// An already prepared deferred attempt cannot acknowledge the change. The submitted scene
    /// must include this exact image registration. Dropping the subscription cancels the callback.
    pub fn on_next_image_presentation(
        &mut self,
        image: &ImageTexture,
        callback: impl FnOnce(ImagePresentation, &mut Window, &mut App) + 'static,
    ) -> Subscription {
        let after_attempt = self.next_candidate_frame_attempt_id;
        let after_submission = self.present_submission_count();
        let image = image.clone();
        let mut callback = Some(callback);
        let (subscription, activate) = self.image_presentation_observers.insert(
            (),
            Box::new(move |receipt, attempt, images, window, cx| {
                if !image.belongs_to(&window.sprite_atlas) || image.validate().is_err() {
                    return false;
                }
                if receipt.submission_count <= after_submission {
                    return true;
                }
                if attempt.is_some_and(|attempt| attempt <= after_attempt) {
                    // An older candidate can consume the request when it reaches the renderer.
                    window.retained_presentation_requested = true;
                    return true;
                }
                let included = images.contains(&(image.tile(), image.shader_flags()));
                if included && let Some(callback) = callback.take() {
                    callback(receipt, window, cx);
                }
                !included
            }),
        );
        activate();
        subscription
    }

    pub(super) fn notify_image_presentations(
        &mut self,
        receipt: ImagePresentation,
        attempt: Option<u64>,
        images: &SubmittedImages,
        cx: &mut App,
    ) {
        let mut first_panic = None;
        self.image_presentation_observers
            .clone()
            .retain(&(), |observer| {
                match catch_unwind(AssertUnwindSafe(|| {
                    observer(receipt, attempt, images, self, cx)
                })) {
                    Ok(keep) => keep,
                    Err(panic) => {
                        retain_first_window_cleanup_panic(
                            &mut first_panic,
                            Err(panic),
                            "image presentation observer",
                        );
                        false
                    }
                }
            });
        if let Some(panic) = first_panic {
            cx.defer(move |_| resume_unwind(panic));
        }
    }

    /// Paints a renderer-local retained texture in ordinary GPUI painter order.
    ///
    /// The complete selected texel region fills `bounds`. Current opacity, rounded corners,
    /// clipping and subtree transforms apply as for ordinary images. An image imported into
    /// another atlas, or before this atlas's latest reset, is refused before scene insertion.
    /// The caller must order writes to the underlying image before the host submission and
    /// keep the recording receipt until that submission's GPU work completes.
    pub fn paint_image_texture(
        &mut self,
        bounds: Bounds<Pixels>,
        corner_radii: Corners<Pixels>,
        image: &ImageTexture,
    ) -> anyhow::Result<()> {
        self.invalidator.debug_assert_paint();
        anyhow::ensure!(
            image.belongs_to(&self.sprite_atlas),
            "image texture belongs to a different atlas"
        );
        image.validate().map_err(|invalidation| {
            anyhow::anyhow!(
                "image texture atlas epoch {} was replaced by epoch {}",
                invalidation.expected_epoch.get(),
                invalidation.actual_epoch.get(),
            )
        })?;
        anyhow::ensure!(
            [
                bounds.origin.x.0,
                bounds.origin.y.0,
                bounds.size.width.0,
                bounds.size.height.0,
                corner_radii.top_left.0,
                corner_radii.top_right.0,
                corner_radii.bottom_right.0,
                corner_radii.bottom_left.0,
            ]
            .into_iter()
            .all(f32::is_finite),
            "image texture paint geometry must be finite"
        );
        if bounds.size.width <= Pixels::ZERO || bounds.size.height <= Pixels::ZERO {
            return Ok(());
        }
        let Some(base_transform) = self.base_primitive_transform() else {
            return Ok(());
        };
        let local_bounds = self.device_local_bounds(bounds);
        let Some(transform) = self.primitive_raster_transform(
            base_transform,
            local_bounds,
            PrimitiveRasterSnap::NearestEdges,
        ) else {
            return Ok(());
        };
        let corner_radii = corner_radii
            .clamp_radii_for_quad_size(bounds.size)
            .scale(self.scale_factor());
        self.insert_scene_primitive(PolychromeSprite {
            order: 0,
            pad: image.shader_flags(),
            tile: image.tile(),
            grayscale: false.into(),
            opacity: self.element_opacity(),
            bounds: local_bounds,
            clip: Default::default(),
            corner_radii,
            transform,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnyWindowHandle, AppContext as _, Context, DevicePixels, HeadlessAtlas, ImageId,
        ImageTextureAlpha, ImageTextureSampling, ImageTextureTransfer, IntoElement, PlatformAtlas,
        PlatformFrameDeliveryMode, PlatformWindowPresentOutcome, Point, Primitive, PrimitiveBatch,
        Render, RenderImageParams, Styled as _, TestAppContext, canvas, fill, point, px, red, size,
    };
    use std::{
        borrow::Cow,
        cell::{Cell, RefCell},
        rc::Rc,
        sync::Arc,
    };

    fn image(
        atlas: Arc<dyn PlatformAtlas>,
        transfer: ImageTextureTransfer,
        alpha: ImageTextureAlpha,
        sampling: ImageTextureSampling,
    ) -> ImageTexture {
        let tile = atlas
            .get_or_insert_with(
                RenderImageParams {
                    image_id: ImageId(831),
                    frame_index: 0,
                }
                .into(),
                &mut || {
                    Ok(Some((
                        size(DevicePixels(2), DevicePixels(2)),
                        Cow::Borrowed(&[0_u8; 16][..]),
                    )))
                },
            )
            .unwrap()
            .unwrap();
        ImageTexture::from_atlas(atlas, tile, transfer, alpha, sampling, Arc::new(())).unwrap()
    }

    struct ImportedImageRoot(Rc<RefCell<Option<ImageTexture>>>);

    impl Render for ImportedImageRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let texture = self.0.borrow().clone();
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    window.paint_quad(fill(bounds, red()));
                    if let Some(texture) = texture {
                        window
                            .paint_image_texture(bounds, Default::default(), &texture)
                            .unwrap();
                    }
                },
            )
            .size_full()
        }
    }

    #[open_gpui::test]
    fn image_presentation_waits_for_a_new_attempt_that_contains_the_image(cx: &mut TestAppContext) {
        let visible = Rc::new(RefCell::new(None));
        cx.defer_next_window_frame_requests();
        let handle: AnyWindowHandle = cx
            .add_window({
                let visible = visible.clone();
                move |_, _| ImportedImageRoot(visible)
            })
            .into();
        let platform = cx.test_window(handle);
        let texture = cx
            .update_window(handle, |_, window, cx| {
                window.active.set(true);
                let texture = image(
                    window.sprite_atlas.clone(),
                    ImageTextureTransfer::Srgb,
                    ImageTextureAlpha::Straight,
                    ImageTextureSampling::Linear,
                );
                *visible.borrow_mut() = Some(texture.clone());
                window.draw(cx).clear(cx);
                texture
            })
            .unwrap();
        let drive = |cx: &TestAppContext| {
            assert!(platform.simulate_scheduled_frame());
            cx.run_until_parked();
        };
        drive(cx);
        drive(cx);
        platform.set_frame_delivery_mode(PlatformFrameDeliveryMode::Deferred);
        cx.update_window(handle, |_, window, cx| {
            window.request_presentation_after_update(cx)
        })
        .unwrap();
        let old = platform.pending_frame_submission().unwrap();
        let receipts = Rc::new(Cell::new(0));
        let _subscription = cx
            .update_window(handle, |_, window, cx| {
                let receipts = receipts.clone();
                let watch = window.on_next_image_presentation(&texture, move |receipt, _, _| {
                    receipts.set(receipt.submission_count);
                });
                window.request_presentation_after_update(cx);
                watch
            })
            .unwrap();
        *visible.borrow_mut() = None;
        cx.update_window(handle, |_, window, _| window.refresh())
            .unwrap();
        assert!(old.complete(PlatformWindowPresentOutcome::Submitted));
        cx.run_until_parked();
        assert_eq!(receipts.get(), 0);
        drive(cx);
        let without_image = platform.pending_frame_submission().unwrap();
        assert!(without_image.complete(PlatformWindowPresentOutcome::Submitted));
        cx.run_until_parked();
        assert_eq!(receipts.get(), 0);
        *visible.borrow_mut() = Some(texture.clone());
        cx.update_window(handle, |_, window, _| window.refresh())
            .unwrap();
        drive(cx);
        let expected = platform.pending_frame_submission().unwrap();
        assert!(expected.complete(PlatformWindowPresentOutcome::Submitted));
        cx.run_until_parked();
        let actual = cx
            .update_window(handle, |_, window, _| window.present_submission_count())
            .unwrap();
        assert_eq!(receipts.get(), actual);

        platform.set_frame_delivery_mode(PlatformFrameDeliveryMode::Synchronous);
        let second_receipt = Rc::new(Cell::new(0));
        let _subscriptions = cx
            .update_window(handle, |_, window, _| {
                let second = image(
                    window.sprite_atlas.clone(),
                    ImageTextureTransfer::Srgb,
                    ImageTextureAlpha::Straight,
                    ImageTextureSampling::Nearest,
                );
                let replacement = second.clone();
                let first =
                    window.on_next_image_presentation(&texture, move |receipt, window, cx| {
                        assert_eq!(receipt.submission_count, actual + 1);
                        *visible.borrow_mut() = Some(replacement);
                        window.draw(cx).clear(cx);
                    });
                let observed = second_receipt.clone();
                let second = window.on_next_image_presentation(&second, move |receipt, _, _| {
                    observed.set(receipt.submission_count);
                });
                window.request_retained_presentation();
                (first, second)
            })
            .unwrap();
        drive(cx);
        assert_eq!(second_receipt.get(), 0);
        drive(cx);
        assert_eq!(second_receipt.get(), actual + 2);
    }

    #[open_gpui::test]
    fn image_texture_refuses_foreign_atlas_even_when_raw_instances_match(cx: &mut TestAppContext) {
        let visual = cx.add_empty_window();
        visual.draw(Point::default(), size(px(80.0), px(80.0)), |_, _| {
            canvas(
                |_, _, _| (),
                |bounds, _, window, _| {
                    let local = image(
                        window.sprite_atlas.clone(),
                        ImageTextureTransfer::Srgb,
                        ImageTextureAlpha::Straight,
                        ImageTextureSampling::Linear,
                    );
                    let foreign = image(
                        Arc::new(HeadlessAtlas::default()),
                        ImageTextureTransfer::Srgb,
                        ImageTextureAlpha::Straight,
                        ImageTextureSampling::Linear,
                    );
                    assert_eq!(
                        local.tile().texture_instance(),
                        foreign.tile().texture_instance()
                    );
                    let before = window.next_frame.scene.len();
                    assert!(
                        window
                            .paint_image_texture(bounds, Corners::default(), &foreign)
                            .is_err()
                    );
                    assert_eq!(window.next_frame.scene.len(), before);
                    window
                        .paint_image_texture(bounds, Corners::default(), &local)
                        .unwrap();
                    assert_eq!(window.next_frame.scene.polychrome_sprites.len(), 1);
                    assert_eq!(window.next_frame.scene.polychrome_sprites[0].pad, 16);
                },
            )
            .size_full()
        });
    }

    #[open_gpui::test]
    fn image_texture_uses_normal_painter_order_and_refuses_nonfinite_geometry(
        cx: &mut TestAppContext,
    ) {
        let visual = cx.add_empty_window();
        visual.draw(Point::default(), size(px(80.0), px(80.0)), |_, _| {
            canvas(
                |_, _, _| (),
                |bounds, _, window, _| {
                    let source = image(
                        window.sprite_atlas.clone(),
                        ImageTextureTransfer::Linear,
                        ImageTextureAlpha::Premultiplied,
                        ImageTextureSampling::Nearest,
                    );
                    let before = window.next_frame.scene.len();
                    let invalid = Bounds::new(point(px(f32::NAN), px(0.0)), bounds.size);
                    assert!(
                        window
                            .paint_image_texture(invalid, Corners::default(), &source)
                            .is_err()
                    );
                    assert_eq!(window.next_frame.scene.len(), before);
                    window.paint_quad(fill(bounds, red()));
                    window
                        .paint_image_texture(bounds, Corners::all(px(4.0)), &source)
                        .unwrap();
                    window.paint_quad(fill(bounds, red()));
                    let scene = &window.next_frame.scene;
                    let sprite = scene.polychrome_sprites.last().unwrap();
                    assert_eq!(sprite.pad, 27);
                    assert_eq!(sprite.tile, source.tile());
                    assert!(sprite.corner_radii.top_left.0 > 0.0);
                    assert_eq!(scene.quads.len(), 2);
                    let image_bounds = Primitive::PolychromeSprite(*sprite)
                        .try_visual_bounds()
                        .unwrap();
                    for quad in &scene.quads {
                        assert_eq!(
                            Primitive::Quad(*quad).try_visual_bounds().unwrap(),
                            image_bounds
                        );
                        assert_eq!(
                            quad.clip.conservative_bounds,
                            sprite.clip.conservative_bounds
                        );
                    }
                    let draws = scene
                        .batches()
                        .flat_map(|batch| {
                            let (kind, range) = match batch {
                                PrimitiveBatch::Quads(range) => ("quad", range),
                                PrimitiveBatch::PolychromeSprites { texture, range } => {
                                    assert_eq!(texture, source.tile().texture_instance());
                                    ("image", range)
                                }
                                other => panic!("unexpected painter-order batch: {other:?}"),
                            };
                            range.map(move |index| (kind, index))
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(draws, [("quad", 0), ("image", 0), ("quad", 1)]);
                },
            )
            .size_full()
        });
    }
}
