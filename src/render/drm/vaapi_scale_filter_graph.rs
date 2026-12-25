use std::ptr;

use ffmpeg_sys_next::*;

pub struct VaapiScaleFilterGraph {
    dst: *mut AVFrame,
    dst_w: i32,
    dst_h: i32,
    graph: *mut AVFilterGraph,
    src_ctx: *mut AVFilterContext,
    sink_ctx: *mut AVFilterContext,
}

impl VaapiScaleFilterGraph {
    /// # Safety
    ///
    /// - `hw_frames_ctx` must be non-null and point to a valid `AVBufferRef` whose
    ///   `data` is an initialized VAAPI `AVHWFramesContext`; its `width`, `height`,
    ///   `format` and `sw_format` are read. The graph keeps its own reference via
    ///   `av_buffer_ref`, so the caller may drop theirs after this call.
    /// - `frame` must be non-null, correctly aligned, dereferenceable for
    ///   `size_of::<AVFrame>()` bytes, and alive and unchanged during the call;
    ///   `width`, `height`, `sample_aspect_ratio`, `colorspace` and `color_range`
    ///   are read to configure the graph.
    /// - No concurrent access: neither another thread nor a reentrant Wayland
    ///   callback on the same thread may modify `frame`, the `AVBufferRef` or the
    ///   `AVHWFramesContext` while the graph is being built. `AVBufferRef`
    ///   refcounts are atomic; these structs are not.
    /// - `libavfilter` must be initialized with the `buffer`, `scale_vaapi` and
    ///   `buffersink` filters registered.
    pub unsafe fn create(
        hw_frames_ctx: *mut AVBufferRef,
        frame: *const AVFrame,
        time_base: ffmpeg_sys_next::AVRational,
        dst_w: i32,
        dst_h: i32,
        dst_fmt: &str,
    ) -> anyhow::Result<Self> {
        unsafe {
            if frame.is_null() {
                anyhow::bail!("frame is null");
            }

            let hwf = &*((*hw_frames_ctx).data as *mut AVHWFramesContext);
            let (src_w, src_h, sar, colorspace, color_range) = {
                (
                    (*frame).width,
                    (*frame).height,
                    (*frame).sample_aspect_ratio,
                    (*frame).colorspace,
                    (*frame).color_range,
                )
            };

            anyhow::ensure!(
                src_w > 0 && src_h > 0 && src_w <= hwf.width && src_h <= hwf.height,
                "Invalid display dimensions {}x{}: must be > 0 and fit within pool {}x{}",
                src_w,
                src_h,
                hwf.width,
                hwf.height
            );

            // ===================
            // args
            // ===================
            let src_args = std::ffi::CString::new(format!(
                "video_size={}x{}:pix_fmt={}:time_base={}/{}",
                src_w, src_h, hwf.sw_format as i32, time_base.num, time_base.den
            ))?;
            let scale_args = std::ffi::CString::new(format!(
                "w={}:h={}:format={}:out_range=full",
                dst_w, dst_h, dst_fmt
            ))?;
            let params = av_buffersrc_parameters_alloc();
            // override src_args
            (*params).format = hwf.format as i32;
            (*params).color_range = color_range;
            (*params).color_space = colorspace;
            (*params).sample_aspect_ratio = sar;
            (*params).hw_frames_ctx = av_buffer_ref(hw_frames_ctx);
            if (*params).hw_frames_ctx.is_null() {
                anyhow::bail!("av_buffer_ref failed");
            }

            let mut graph = avfilter_graph_alloc();
            if graph.is_null() {
                anyhow::bail!("avfilter_graph_alloc failed");
            }

            // ===================
            // src_filter
            // ===================
            let src_filter = avfilter_get_by_name(c"buffer".as_ptr());
            if src_filter.is_null() {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("avfilter_get_by_name('buffer') failed");
            }
            let mut src_ctx: *mut AVFilterContext = ptr::null_mut();
            let ret = avfilter_graph_create_filter(
                &mut src_ctx,
                src_filter,
                c"in".as_ptr(),
                src_args.as_ptr(),
                ptr::null_mut(),
                graph,
            );
            if ret < 0 {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("create buffer src failed: {}", ret);
            }
            let ret = av_buffersrc_parameters_set(src_ctx, params);
            if ret < 0 {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("av_buffersrc_parameters_set failed: {}", ret);
            }
            av_buffer_unref(&mut (*params).hw_frames_ctx);
            av_free(params as *mut std::ffi::c_void);

            // ===================
            // scale_filter
            // ===================
            let scale_filter = avfilter_get_by_name(c"scale_vaapi".as_ptr());
            if scale_filter.is_null() {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("avfilter_get_by_name('scale_vaapi') failed");
            }
            let mut scale_ctx: *mut AVFilterContext = ptr::null_mut();
            let ret = avfilter_graph_create_filter(
                &mut scale_ctx,
                scale_filter,
                c"scale".as_ptr(),
                scale_args.as_ptr(),
                ptr::null_mut(),
                graph,
            );
            if ret < 0 {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("create scale_vaapi failed: {}", ret);
            }

            // ===================
            // sink_filter
            // ===================
            let sink_filter = avfilter_get_by_name(c"buffersink".as_ptr());
            if sink_filter.is_null() {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("avfilter_get_by_name('buffersink') failed");
            }
            let sink_ctx = avfilter_graph_alloc_filter(graph, sink_filter, c"out".as_ptr());
            let fmt = AVPixelFormat::AV_PIX_FMT_VAAPI;
            let ret = av_opt_set_array(
                sink_ctx as *mut std::ffi::c_void,
                c"pixel_formats".as_ptr(), // no AV_OPT_FLAG_RUNTIME_PARAM
                AV_OPT_SEARCH_CHILDREN,    // search_flags
                0,                         // start_elem
                1,                         // nb_elems
                AVOptionType::AV_OPT_TYPE_PIXEL_FMT,
                &fmt as *const _ as *const std::ffi::c_void,
            );
            if ret < 0 {
                avfilter_graph_free(&mut graph);
                if ret == AVERROR_OPTION_NOT_FOUND {
                    anyhow::bail!("av_opt_set_array failed: AVERROR_OPTION_NOT_FOUND");
                } else {
                    anyhow::bail!("av_opt_set_array failed: {}", ret);
                }
            }
            let ret = avfilter_init_str(sink_ctx, std::ptr::null());
            if ret < 0 {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("avfilter_init_str failed: {}", ret);
            }

            // ===================
            // link
            // ===================
            let ret = avfilter_link(src_ctx, 0, scale_ctx, 0);
            if ret < 0 {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("link src->scale failed: {}", ret);
            }
            let ret = avfilter_link(scale_ctx, 0, sink_ctx, 0);
            if ret < 0 {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("link scale->sink failed: {}", ret);
            }

            let ret = avfilter_graph_config(graph, ptr::null_mut());
            if ret < 0 {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("avfilter_graph_config failed: {}", ret);
            }

            let dst = av_frame_alloc();
            if dst.is_null() {
                avfilter_graph_free(&mut graph);
                anyhow::bail!("av_frame_alloc failed");
            }

            Ok(VaapiScaleFilterGraph {
                dst,
                dst_w,
                dst_h,
                graph,
                src_ctx,
                sink_ctx,
            })
        }
    }

    /// # Safety
    ///
    /// - `src` must be a live `AVFrame` from `av_frame_alloc()`, with
    ///   `format == AV_PIX_FMT_VAAPI` and an `hw_frames_ctx` compatible with the
    ///   graph's. It is not consumed: `AV_BUFFERSRC_FLAG_KEEP_REF` makes buffersrc
    ///   clone its references, leaving `src` intact and owned by the caller.
    /// - No concurrent access: neither another thread nor a reentrant Wayland
    ///   callback on the same thread may modify `src`, the `AVBufferRef` or the
    ///   `AVHWFramesContext` while the graph is being built. `AVBufferRef`
    ///   refcounts are atomic; these structs are not.
    pub unsafe fn convert(&mut self, src: *mut AVFrame) -> anyhow::Result<*const AVFrame> {
        unsafe {
            av_frame_unref(self.dst);

            let ret =
                av_buffersrc_add_frame_flags(self.src_ctx, src, AV_BUFFERSRC_FLAG_KEEP_REF as i32);

            if ret < 0 {
                anyhow::bail!("buffersrc_add_frame failed: {}", ret);
            }

            let ret = av_buffersink_get_frame(self.sink_ctx, self.dst);
            if ret < 0 {
                if ret == AVERROR(EAGAIN) {
                    anyhow::bail!("VaapiScaleFilterGraph needs more input");
                }
                anyhow::bail!("buffersink_get_frame failed: {}", ret);
            }

            Ok(self.dst)
        }
    }

    pub fn dst_w(&self) -> i32 {
        self.dst_w
    }

    pub fn dst_h(&self) -> i32 {
        self.dst_h
    }
}

impl Drop for VaapiScaleFilterGraph {
    fn drop(&mut self) {
        unsafe {
            avfilter_graph_free(&mut self.graph);
            av_frame_free(&mut self.dst);
        }
    }
}
