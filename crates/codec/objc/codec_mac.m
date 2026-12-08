#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>

#include <pthread.h>
#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>

static const uint8_t ANNEXB_START[4] = {0x00, 0x00, 0x00, 0x01};

typedef struct {
    uint8_t *data;
    size_t len;
    size_t cap;
} VdByteBuf;

static void buf_reset(VdByteBuf *b) {
    b->len = 0;
}

static void buf_append(VdByteBuf *b, const uint8_t *src, size_t n) {
    if (n == 0) return;
    if (b->len + n > b->cap) {
        size_t new_cap = b->cap ? b->cap * 2 : 65536;
        while (new_cap < b->len + n) new_cap *= 2;
        uint8_t *next = (uint8_t *)realloc(b->data, new_cap);
        if (!next) return;
        b->data = next;
        b->cap = new_cap;
    }
    memcpy(b->data + b->len, src, n);
    b->len += n;
}

static void buf_free(VdByteBuf *b) {
    free(b->data);
    b->data = NULL;
    b->len = 0;
    b->cap = 0;
}

// ======================= HARDWARE ENCODER (VideoToolbox) =======================

typedef struct {
    VTCompressionSessionRef session;
    uint16_t width;
    uint16_t height;
    bool is_hevc;
    bool full_range;
    uint32_t base_bitrate_bps;
    bool refinement_boost_active;
    double start_time_sec;
    double last_pts_sec;
    bool has_pts;
    pthread_mutex_t mu;
    pthread_cond_t cv;
    uint64_t submitted_seq;
    uint64_t completed_seq;
    VdByteBuf out_buf;
    VdByteBuf ready_buf;
    bool ready_is_keyframe;
    bool ready_ok;
    /// LTR token (kVTSampleAttachmentKey_RequireLTRAcknowledgementToken) of the ready frame, or -1.
    int64_t ready_ltr_token;
    /// True if the session runs with Long Term Reference frames (low-latency rate control only).
    bool ltr_enabled;
    /// LTR tokens confirmed by the receiver, passed to the encoder with the next frame.
    CFMutableArrayRef pending_ltr_acks;
} VdVtEncoder;

static void vt_apply_rate_limits_ex(VTCompressionSessionRef session, uint32_t bitrate_bps, uint32_t cap_num, uint32_t cap_den) {
    int32_t br = (int32_t)bitrate_bps;
    CFNumberRef br_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &br);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, br_num);
    CFRelease(br_num);

    // AverageBitRate alone is a long-term target: on dense screen content (scrolling text) the
    // hardware encoder overshot it ~4x (measured on M4: 50 Mbps at a 12 Mbps target), flooding the
    // link. A hard cap of 1.5x the target per 1s window holds it near target (~16 Mbps).
    int64_t bytes_per_window = ((int64_t)bitrate_bps / 8) * (int64_t)cap_num / (int64_t)cap_den;
    double window_sec = 1.0;
    CFNumberRef bytes_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt64Type, &bytes_per_window);
    CFNumberRef sec_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberDoubleType, &window_sec);
    const void *vals[2] = { bytes_num, sec_num };
    CFArrayRef limits = CFArrayCreate(kCFAllocatorDefault, vals, 2, &kCFTypeArrayCallBacks);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_DataRateLimits, limits);
    CFRelease(limits);
    CFRelease(bytes_num);
    CFRelease(sec_num);
}

static void vt_apply_rate_limits(VTCompressionSessionRef session, uint32_t bitrate_bps) {
    vt_apply_rate_limits_ex(session, bitrate_bps, 3, 2);
}

static void vt_encode_output_cb(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    (void)infoFlags;
    VdVtEncoder *enc = (VdVtEncoder *)outputCallbackRefCon;
    uint64_t seq = (uint64_t)(uintptr_t)sourceFrameRefCon;

    pthread_mutex_lock(&enc->mu);
    buf_reset(&enc->out_buf);
    enc->ready_ok = false;

    // Low-latency rate control may drop a frame entirely: VideoToolbox then emits an empty sample.
    if (status == noErr && sampleBuffer && CMSampleBufferDataIsReady(sampleBuffer)
        && CMSampleBufferGetTotalSampleSize(sampleBuffer) > 0) {
        bool is_keyframe = true;
        int64_t ltr_token = -1;
        CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
        if (attachments && CFArrayGetCount(attachments) > 0) {
            CFDictionaryRef dict = CFArrayGetValueAtIndex(attachments, 0);
            if (dict && CFDictionaryContainsKey(dict, kCMSampleAttachmentKey_NotSync)) {
                is_keyframe = false;
            }
            if (@available(macOS 12.0, *)) {
                CFNumberRef tok = dict ? CFDictionaryGetValue(dict, kVTSampleAttachmentKey_RequireLTRAcknowledgementToken) : NULL;
                if (tok && CFGetTypeID(tok) == CFNumberGetTypeID()) {
                    CFNumberGetValue(tok, kCFNumberSInt64Type, &ltr_token);
                }
            }
        }

        // Prepend Annex-B VPS/SPS/PPS before every IDR keyframe so macOS/Windows decoders start cleanly.
        CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
        if (is_keyframe && fmt) {
            if (enc->is_hevc) {
                size_t ps_count = 0;
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, 0, NULL, NULL, &ps_count, NULL);
                for (size_t i = 0; i < ps_count; i++) {
                    const uint8_t *ps = NULL;
                    size_t ps_len = 0;
                    if (CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, i, &ps, &ps_len, NULL, NULL) == noErr && ps && ps_len > 0) {
                        buf_append(&enc->out_buf, ANNEXB_START, 4);
                        buf_append(&enc->out_buf, ps, ps_len);
                    }
                }
            } else {
                size_t ps_count = 0;
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, 0, NULL, NULL, &ps_count, NULL);
                for (size_t i = 0; i < ps_count; i++) {
                    const uint8_t *ps = NULL;
                    size_t ps_len = 0;
                    if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, i, &ps, &ps_len, NULL, NULL) == noErr && ps && ps_len > 0) {
                        buf_append(&enc->out_buf, ANNEXB_START, 4);
                        buf_append(&enc->out_buf, ps, ps_len);
                    }
                }
            }
        }

        CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sampleBuffer);
        if (block) {
            size_t total_len = 0;
            char *data_ptr = NULL;
            if (CMBlockBufferGetDataPointer(block, 0, NULL, &total_len, &data_ptr) == noErr && data_ptr) {
                size_t offset = 0;
                while (offset + 4 <= total_len) {
                    uint32_t nalu_len = ((uint32_t)(uint8_t)data_ptr[offset] << 24)
                                      | ((uint32_t)(uint8_t)data_ptr[offset + 1] << 16)
                                      | ((uint32_t)(uint8_t)data_ptr[offset + 2] << 8)
                                      | ((uint32_t)(uint8_t)data_ptr[offset + 3]);
                    offset += 4;
                    if (nalu_len == 0 || offset + nalu_len > total_len) break;
                    buf_append(&enc->out_buf, ANNEXB_START, 4);
                    buf_append(&enc->out_buf, (const uint8_t *)(data_ptr + offset), nalu_len);
                    offset += nalu_len;
                }
            }
        }

        if (enc->out_buf.len > 0) {
            // Swap buffers in O(1) so caller reads safely after unlock.
            VdByteBuf tmp = enc->ready_buf;
            enc->ready_buf = enc->out_buf;
            enc->out_buf = tmp;
            enc->ready_is_keyframe = is_keyframe;
            enc->ready_ltr_token = ltr_token;
            enc->ready_ok = true;
        }
    }

    if (seq > enc->completed_seq) {
        enc->completed_seq = seq;
    } else {
        enc->completed_seq++;
    }
    pthread_cond_signal(&enc->cv);
    pthread_mutex_unlock(&enc->mu);
}

void *vd_vt_encoder_create(
    uint16_t width,
    uint16_t height,
    uint32_t bitrate_bps,
    uint8_t fps,
    bool use_hevc,
    uint8_t chroma_mode,
    bool loss_resilient,
    bool full_range
) {
    VdVtEncoder *enc = (VdVtEncoder *)calloc(1, sizeof(VdVtEncoder));
    if (!enc) return NULL;
    enc->width = width;
    enc->height = height;
    enc->is_hevc = use_hevc;
    enc->full_range = full_range;
    enc->base_bitrate_bps = bitrate_bps;
    pthread_mutex_init(&enc->mu, NULL);
    pthread_cond_init(&enc->cv, NULL);

    CMVideoCodecType codec = use_hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
    CFMutableDictionaryRef spec = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 4, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFDictionarySetValue(spec, kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder, kCFBooleanTrue);
    CFDictionarySetValue(spec, kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder, kCFBooleanTrue);
    // Loss-resilient mode: low-latency rate control is the only VideoToolbox mode offering Long
    // Term Reference frames (IDR-free loss recovery). It costs encode time (measured on M4 HEVC:
    // 4K 10ms -> 19ms, 1080p 3.6ms -> 7.2ms), so it is only enabled for lossy paths.
    if (loss_resilient) {
        if (@available(macOS 11.3, *)) {
            CFDictionarySetValue(spec, kVTVideoEncoderSpecification_EnableLowLatencyRateControl, kCFBooleanTrue);
        }
    }

    // Request matching internal pixel format when full-range or 4:2:2 10-bit is enabled so BGRA
    // inputs convert cleanly to the target range/subsampling and stamp matching VUI flags.
    CFMutableDictionaryRef src_attrs = NULL;
    if (full_range || chroma_mode == 4) {
        int32_t src_pf = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        if (chroma_mode == 4 && use_hevc) {
            src_pf = full_range
                ? kCVPixelFormatType_422YpCbCr10BiPlanarFullRange
                : kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange;
        } else if (chroma_mode == 3 && use_hevc) {
            src_pf = full_range
                ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
                : kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
        } else if (full_range) {
            src_pf = kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
        }
        src_attrs = CFDictionaryCreateMutable(
            kCFAllocatorDefault, 1, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
        );
        CFNumberRef pf_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &src_pf);
        CFDictionarySetValue(src_attrs, kCVPixelBufferPixelFormatTypeKey, pf_num);
        CFRelease(pf_num);
    }

    OSStatus st = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        (int32_t)width,
        (int32_t)height,
        codec,
        spec,
        src_attrs,
        NULL,
        vt_encode_output_cb,
        enc,
        &enc->session
    );
    if (st != noErr || !enc->session) {
        // Fallback for legacy Intel Macs without low-latency rate control or strict hardware HEVC.
        if (@available(macOS 11.3, *)) {
            CFDictionaryRemoveValue(spec, kVTVideoEncoderSpecification_EnableLowLatencyRateControl);
        }
        CFDictionaryRemoveValue(spec, kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder);
        st = VTCompressionSessionCreate(
            kCFAllocatorDefault,
            (int32_t)width,
            (int32_t)height,
            codec,
            spec,
            src_attrs,
            NULL,
            vt_encode_output_cb,
            enc,
            &enc->session
        );
    }
    CFRelease(spec);
    if (src_attrs) CFRelease(src_attrs);

    if (st != noErr || !enc->session) {
        pthread_cond_destroy(&enc->cv);
        pthread_mutex_destroy(&enc->mu);
        free(enc);
        return NULL;
    }

    // Ultra-low-latency 4K@60/120fps tuning: zero B-frame reordering!
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    if (@available(macOS 11.0, *)) {
        // Only prioritize speed over quality when low-latency rate control is active or when
        // exceeding 4K@60fps pixel rate; normal 1080p/2K/4K@60fps gets sharper text encoding.
        uint64_t pixel_rate = (uint64_t)width * (uint64_t)height * (uint64_t)(fps > 0 ? fps : 60);
        bool prioritize_speed = loss_resilient || (pixel_rate > (uint64_t)3840 * 2160 * 60);
        VTSessionSetProperty(
            enc->session,
            kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
            prioritize_speed ? kCFBooleanTrue : kCFBooleanFalse
        );
    }

    // Explicit BT.709 color VUI so macOS -> Windows cross-platform colors match accurately.
    VTSessionSetProperty(
        enc->session,
        kVTCompressionPropertyKey_ColorPrimaries,
        kCVImageBufferColorPrimaries_ITU_R_709_2
    );
    VTSessionSetProperty(
        enc->session,
        kVTCompressionPropertyKey_TransferFunction,
        kCVImageBufferTransferFunction_ITU_R_709_2
    );
    VTSessionSetProperty(
        enc->session,
        kVTCompressionPropertyKey_YCbCrMatrix,
        kCVImageBufferYCbCrMatrix_ITU_R_709_2
    );

    // Optional HEVC Main10 (chroma_mode == 3) or Main 4:2:2 10-bit (chroma_mode == 4, Apple Silicon).
    // VideoToolbox has no hardware HEVC 4:4:4 encoder, so 4:4:4 requests map to 4:2:0 in Rust.
    if (use_hevc) {
        OSStatus prof_st = noErr;
        if (chroma_mode == 4) {
            if (@available(macOS 12.3, *)) {
                prof_st = VTSessionSetProperty(
                    enc->session,
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_HEVC_Main42210_AutoLevel
                );
            } else {
                prof_st = -1;
            }
        } else if (chroma_mode == 3) {
            prof_st = VTSessionSetProperty(
                enc->session,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_HEVC_Main10_AutoLevel
            );
        } else {
            prof_st = VTSessionSetProperty(
                enc->session,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_HEVC_Main_AutoLevel
            );
        }
        if (prof_st != noErr && (chroma_mode == 3 || chroma_mode == 4)) {
            VTCompressionSessionInvalidate(enc->session);
            CFRelease(enc->session);
            pthread_cond_destroy(&enc->cv);
            pthread_mutex_destroy(&enc->mu);
            free(enc);
            return NULL;
        }
    }

    int32_t fps_val = (int32_t)(fps > 0 ? fps : 60);
    int32_t max_kf = fps_val * 15;
    CFNumberRef kf_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &max_kf);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_MaxKeyFrameInterval, kf_num);
    CFRelease(kf_num);

    CFNumberRef fps_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &fps_val);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_ExpectedFrameRate, fps_num);
    CFRelease(fps_num);

    vt_apply_rate_limits(enc->session, bitrate_bps);

    enc->ready_ltr_token = -1;
    enc->pending_ltr_acks = CFArrayCreateMutable(kCFAllocatorDefault, 0, &kCFTypeArrayCallBacks);
    enc->ltr_enabled = false;
    if (loss_resilient) {
        if (@available(macOS 12.0, *)) {
            enc->ltr_enabled =
                VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_EnableLTR, kCFBooleanTrue) == noErr;
        }
    }
    enc->start_time_sec = CFAbsoluteTimeGetCurrent();
    enc->has_pts = false;

    VTCompressionSessionPrepareToEncodeFrames(enc->session);
    return enc;
}

void vd_vt_encoder_set_bitrate(void *raw_enc, uint32_t bitrate_bps) {
    if (!raw_enc) return;
    VdVtEncoder *enc = (VdVtEncoder *)raw_enc;
    enc->base_bitrate_bps = bitrate_bps;
    enc->refinement_boost_active = false;
    vt_apply_rate_limits(enc->session, bitrate_bps);
}

/// Core zero-copy encode path: feeds an existing IOSurface-backed `CVPixelBufferRef` straight into
/// Apple Silicon Media Engine without flushing the session via `CompleteFrames` unless timed out.
bool vd_vt_encoder_ltr_enabled(void *raw_enc) {
    return raw_enc && ((VdVtEncoder *)raw_enc)->ltr_enabled;
}

/// Queues a receiver-confirmed LTR token; it is handed to VideoToolbox with the next frame.
void vd_vt_encoder_ack_ltr(void *raw_enc, int64_t token) {
    if (!raw_enc || token < 0) return;
    VdVtEncoder *enc = (VdVtEncoder *)raw_enc;
    if (!enc->ltr_enabled) return;
    CFNumberRef n = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt64Type, &token);
    pthread_mutex_lock(&enc->mu);
    CFArrayAppendValue(enc->pending_ltr_acks, n);
    pthread_mutex_unlock(&enc->mu);
    CFRelease(n);
}

bool vd_vt_encoder_encode_pixelbuffer(
    void *raw_enc,
    void *raw_pb,
    bool force_keyframe,
    bool force_ltr_refresh,
    bool is_refinement,
    const uint8_t **out_ptr,
    size_t *out_len,
    bool *out_is_keyframe,
    int64_t *out_ltr_token
) {
    if (!raw_enc || !raw_pb || !out_ptr || !out_len || !out_is_keyframe || !out_ltr_token) return false;
    VdVtEncoder *enc = (VdVtEncoder *)raw_enc;
    CVPixelBufferRef pb = (CVPixelBufferRef)raw_pb;

    // Static refinement frame: temporarily lift DataRateLimits and raise target bitrate headroom
    // so residual text edges sharpen cleanly; restore steady limits on the next motion frame.
    if (is_refinement && !force_keyframe && !force_ltr_refresh) {
        uint64_t boosted = (uint64_t)enc->base_bitrate_bps * 3;
        if (boosted < 32000000ULL) boosted = 32000000ULL;
        if (boosted > 150000000ULL) boosted = 150000000ULL;
        vt_apply_rate_limits_ex(enc->session, (uint32_t)boosted, 5, 2);
        enc->refinement_boost_active = true;
    } else if (enc->refinement_boost_active) {
        vt_apply_rate_limits(enc->session, enc->base_bitrate_bps);
        enc->refinement_boost_active = false;
    }

    CFMutableDictionaryRef props = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 3, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    if (force_keyframe) {
        CFDictionarySetValue(props, kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue);
    }
    if (@available(macOS 12.0, *)) {
        if (enc->ltr_enabled) {
            pthread_mutex_lock(&enc->mu);
            if (CFArrayGetCount(enc->pending_ltr_acks) > 0) {
                CFArrayRef acks = CFArrayCreateCopy(kCFAllocatorDefault, enc->pending_ltr_acks);
                CFArrayRemoveAllValues(enc->pending_ltr_acks);
                pthread_mutex_unlock(&enc->mu);
                CFDictionarySetValue(props, kVTEncodeFrameOptionKey_AcknowledgedLTRTokens, acks);
                CFRelease(acks);
            } else {
                pthread_mutex_unlock(&enc->mu);
            }
            if (force_ltr_refresh && !force_keyframe) {
                CFDictionarySetValue(props, kVTEncodeFrameOptionKey_ForceLTRRefresh, kCFBooleanTrue);
            }
        }
    }

    double now_sec = CFAbsoluteTimeGetCurrent() - enc->start_time_sec;
    double pts_sec = 0.0;
    if (enc->has_pts) {
        double delta = now_sec - enc->last_pts_sec;
        if (delta < 0.002) delta = 0.002;
        if (delta > 0.5) delta = 0.5;
        pts_sec = enc->last_pts_sec + delta;
    }
    enc->last_pts_sec = pts_sec;
    enc->has_pts = true;
    CMTime pts = CMTimeMakeWithSeconds(pts_sec, 90000);

    pthread_mutex_lock(&enc->mu);
    uint64_t target_seq = ++enc->submitted_seq;
    enc->ready_ok = false;
    pthread_mutex_unlock(&enc->mu);

    OSStatus st = VTCompressionSessionEncodeFrame(
        enc->session,
        pb,
        pts,
        kCMTimeInvalid,
        props,
        (void *)(uintptr_t)target_seq,
        NULL
    );
    if (props) CFRelease(props);
    if (st != noErr) {
        return false;
    }

    // Immediate emission of this specific frame (avoids Apple Silicon's ~16ms batch coalesce wait!).
    VTCompressionSessionCompleteFrames(enc->session, pts);

    pthread_mutex_lock(&enc->mu);
    bool ok = enc->ready_ok && enc->ready_buf.len > 0;
    if (ok) {
        *out_ptr = enc->ready_buf.data;
        *out_len = enc->ready_buf.len;
        *out_is_keyframe = enc->ready_is_keyframe;
        *out_ltr_token = enc->ready_ltr_token;
    }
    pthread_mutex_unlock(&enc->mu);
    return ok;
}

bool vd_vt_encoder_encode_bgra(
    void *raw_enc,
    const uint8_t *bgra,
    uint32_t stride,
    bool force_keyframe,
    bool force_ltr_refresh,
    bool is_refinement,
    const uint8_t **out_ptr,
    size_t *out_len,
    bool *out_is_keyframe,
    int64_t *out_ltr_token
) {
    if (!raw_enc || !bgra || !out_ptr || !out_len || !out_is_keyframe || !out_ltr_token) return false;
    VdVtEncoder *enc = (VdVtEncoder *)raw_enc;

    CVPixelBufferRef pb = NULL;
    CVReturn cr = CVPixelBufferCreateWithBytes(
        kCFAllocatorDefault,
        enc->width,
        enc->height,
        kCVPixelFormatType_32BGRA,
        (void *)bgra,
        stride,
        NULL,
        NULL,
        NULL,
        &pb
    );
    if (cr != kCVReturnSuccess || !pb) return false;

    bool ok = vd_vt_encoder_encode_pixelbuffer(
        raw_enc,
        (void *)pb,
        force_keyframe,
        force_ltr_refresh,
        is_refinement,
        out_ptr,
        out_len,
        out_is_keyframe,
        out_ltr_token
    );
    CVPixelBufferRelease(pb);
    return ok;
}

/// Helper for 4K@120fps zero-copy benchmarks: creates an IOSurface-backed NV12 `CVPixelBufferRef`.
void *vd_vt_create_test_nv12_iosurface(uint16_t width, uint16_t height) {
    CFMutableDictionaryRef attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 1, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFMutableDictionaryRef io_props = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFDictionarySetValue(attrs, kCVPixelBufferIOSurfacePropertiesKey, io_props);
    CFRelease(io_props);

    CVPixelBufferRef pb = NULL;
    CVReturn cr = CVPixelBufferCreate(
        kCFAllocatorDefault,
        width,
        height,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        attrs,
        &pb
    );
    CFRelease(attrs);
    if (cr != kCVReturnSuccess || !pb) return NULL;

    CVPixelBufferLockBaseAddress(pb, 0);
    uint8_t *y_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
    size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
    uint8_t *uv_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
    size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
    size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
    if (y_plane && uv_plane) {
        for (size_t y = 0; y < height; y++) {
            memset(y_plane + y * y_stride, (uint8_t)(24 + (y & 0x7F)), width);
        }
        for (size_t y = 0; y < uv_h; y++) {
            memset(uv_plane + y * uv_stride, 128, width);
        }
    }
    CVPixelBufferUnlockBaseAddress(pb, 0);
    return (void *)pb;
}

/// Helper for 4K 10-bit P010 zero-copy benchmarks: creates an IOSurface-backed P010 `CVPixelBufferRef`.
void *vd_vt_create_test_p010_iosurface(uint16_t width, uint16_t height) {
    CFMutableDictionaryRef attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 2, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFMutableDictionaryRef io_props = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFDictionarySetValue(attrs, kCVPixelBufferIOSurfacePropertiesKey, io_props);
    CFRelease(io_props);
    CFDictionarySetValue(attrs, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);

    CVPixelBufferRef pb = NULL;
    CVReturn cr = CVPixelBufferCreate(
        kCFAllocatorDefault,
        width,
        height,
        kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
        attrs,
        &pb
    );
    CFRelease(attrs);
    if (cr != kCVReturnSuccess || !pb) return NULL;

    CVPixelBufferLockBaseAddress(pb, 0);
    uint16_t *y_plane = (uint16_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
    size_t y_stride_u16 = CVPixelBufferGetBytesPerRowOfPlane(pb, 0) / 2;
    uint16_t *uv_plane = (uint16_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
    size_t uv_stride_u16 = CVPixelBufferGetBytesPerRowOfPlane(pb, 1) / 2;
    size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
    if (y_plane && uv_plane) {
        for (size_t y = 0; y < height; y++) {
            uint16_t yval = (uint16_t)((64 + ((y * 3) & 0x2FF)) << 6);
            for (size_t x = 0; x < width; x++) {
                y_plane[y * y_stride_u16 + x] = yval;
            }
        }
        for (size_t y = 0; y < uv_h; y++) {
            for (size_t x = 0; x < width; x++) {
                uv_plane[y * uv_stride_u16 + x] = (uint16_t)(512 << 6);
            }
        }
    }
    CVPixelBufferUnlockBaseAddress(pb, 0);
    return (void *)pb;
}

/// Helper for P010 color-accuracy tests: creates a solid 10-bit P010 IOSurface with exact (y10, u10, v10).
void *vd_vt_create_test_p010_solid_iosurface(
    uint16_t width,
    uint16_t height,
    uint16_t y10,
    uint16_t u10,
    uint16_t v10,
    bool full_range
) {
    CFMutableDictionaryRef attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 2, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFMutableDictionaryRef io_props = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFDictionarySetValue(attrs, kCVPixelBufferIOSurfacePropertiesKey, io_props);
    CFRelease(io_props);
    CFDictionarySetValue(attrs, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);

    OSType pf = full_range
        ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
        : kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
    CVPixelBufferRef pb = NULL;
    CVReturn cr = CVPixelBufferCreate(kCFAllocatorDefault, width, height, pf, attrs, &pb);
    CFRelease(attrs);
    if (cr != kCVReturnSuccess || !pb) return NULL;

    CVPixelBufferLockBaseAddress(pb, 0);
    uint16_t *y_plane = (uint16_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
    size_t y_stride_u16 = CVPixelBufferGetBytesPerRowOfPlane(pb, 0) / 2;
    uint16_t *uv_plane = (uint16_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
    size_t uv_stride_u16 = CVPixelBufferGetBytesPerRowOfPlane(pb, 1) / 2;
    size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
    uint16_t y_word = (uint16_t)((y10 & 0x3FFu) << 6);
    uint16_t u_word = (uint16_t)((u10 & 0x3FFu) << 6);
    uint16_t v_word = (uint16_t)((v10 & 0x3FFu) << 6);
    if (y_plane && uv_plane) {
        for (size_t y = 0; y < height; y++) {
            for (size_t x = 0; x < width; x++) {
                y_plane[y * y_stride_u16 + x] = y_word;
            }
        }
        size_t uv_pairs = (width + 1) / 2;
        for (size_t y = 0; y < uv_h; y++) {
            for (size_t x = 0; x < uv_pairs; x++) {
                uv_plane[y * uv_stride_u16 + x * 2 + 0] = u_word;
                uv_plane[y * uv_stride_u16 + x * 2 + 1] = v_word;
            }
        }
    }
    CVPixelBufferUnlockBaseAddress(pb, 0);
    return (void *)pb;
}

void vd_vt_encoder_destroy(void *raw_enc) {
    if (!raw_enc) return;
    VdVtEncoder *enc = (VdVtEncoder *)raw_enc;
    if (enc->session) {
        VTCompressionSessionInvalidate(enc->session);
        CFRelease(enc->session);
    }
    buf_free(&enc->out_buf);
    buf_free(&enc->ready_buf);
    if (enc->pending_ltr_acks) CFRelease(enc->pending_ltr_acks);
    pthread_cond_destroy(&enc->cv);
    pthread_mutex_destroy(&enc->mu);
    free(enc);
}

// ======================= HARDWARE DECODER (VideoToolbox) =======================

typedef struct {
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef format_desc;
    bool is_hevc;
    bool zero_copy_mode;
    uint16_t out_width;
    uint16_t out_height;
    uint8_t out_pix_fmt; // 0 = BGRA, 1 = NV12, 2 = P010
    bool out_full_range;
    VdByteBuf vps;
    VdByteBuf sps;
    VdByteBuf pps;
    VdByteBuf bgra_out;
    CVPixelBufferRef out_pb;
    bool decoded_ok;
} VdVtDecoder;

static void vt_decode_output_cb(
    void *decompressionOutputRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTDecodeInfoFlags infoFlags,
    CVImageBufferRef imageBuffer,
    CMTime presentationTimeStamp,
    CMTime presentationDuration
) {
    (void)sourceFrameRefCon;
    (void)infoFlags;
    (void)presentationTimeStamp;
    (void)presentationDuration;
    VdVtDecoder *dec = (VdVtDecoder *)decompressionOutputRefCon;
    if (status != noErr || !imageBuffer) {
        dec->decoded_ok = false;
        return;
    }

    size_t w = CVPixelBufferGetWidth(imageBuffer);
    size_t h = CVPixelBufferGetHeight(imageBuffer);
    if (w == 0 || h == 0) {
        dec->decoded_ok = false;
        return;
    }

    // Zero-copy GPU path: retain the IOSurface-backed CVPixelBufferRef directly for CVMetalTextureCache.
    // Zero CPU lock, zero byte copies (~12.4MB/frame saved at 4K!).
    if (dec->zero_copy_mode) {
        if (dec->out_pb) {
            CVPixelBufferRelease(dec->out_pb);
            dec->out_pb = NULL;
        }
        CVPixelBufferRetain(imageBuffer);
        dec->out_pb = imageBuffer;
        dec->out_width = (uint16_t)w;
        dec->out_height = (uint16_t)h;
        OSType pf = CVPixelBufferGetPixelFormatType(imageBuffer);
        dec->out_full_range = (
            pf == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ||
            pf == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange ||
            pf == kCVPixelFormatType_422YpCbCr10BiPlanarFullRange
        );
        if (pf == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
            pf == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange ||
            pf == kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange ||
            pf == kCVPixelFormatType_422YpCbCr10BiPlanarFullRange) {
            dec->out_pix_fmt = 2; // P010 / 10-bit biplanar
        } else if (pf == kCVPixelFormatType_32BGRA) {
            dec->out_pix_fmt = 0; // BGRA 4:4:4
        } else {
            dec->out_pix_fmt = 1; // NV12 8-bit
        }
        dec->decoded_ok = true;
        return;
    }

    OSType cpu_pf = CVPixelBufferGetPixelFormatType(imageBuffer);
    dec->out_full_range = (
        cpu_pf == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ||
        cpu_pf == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange ||
        cpu_pf == kCVPixelFormatType_422YpCbCr10BiPlanarFullRange
    );
    CVPixelBufferLockBaseAddress(imageBuffer, kCVPixelBufferLock_ReadOnly);

    buf_reset(&dec->bgra_out);
    if (CVPixelBufferIsPlanar(imageBuffer) && CVPixelBufferGetPlaneCount(imageBuffer) >= 2) {
        const uint8_t *y_base = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(imageBuffer, 0);
        size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(imageBuffer, 0);
        const uint8_t *uv_base = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(imageBuffer, 1);
        size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(imageBuffer, 1);
        size_t uv_h = CVPixelBufferGetHeightOfPlane(imageBuffer, 1);
        if (y_base && uv_base) {
            if (y_stride == w) {
                buf_append(&dec->bgra_out, y_base, w * h);
            } else {
                for (size_t y = 0; y < h; y++) {
                    buf_append(&dec->bgra_out, y_base + y * y_stride, w);
                }
            }
            size_t uv_row_bytes = (w + 1) & ~(size_t)1;
            if (uv_stride == uv_row_bytes) {
                buf_append(&dec->bgra_out, uv_base, uv_row_bytes * uv_h);
            } else {
                for (size_t y = 0; y < uv_h; y++) {
                    buf_append(&dec->bgra_out, uv_base + y * uv_stride, uv_row_bytes);
                }
            }
            dec->out_width = (uint16_t)w;
            dec->out_height = (uint16_t)h;
            dec->decoded_ok = true;
        }
    }
    CVPixelBufferUnlockBaseAddress(imageBuffer, kCVPixelBufferLock_ReadOnly);
}

static bool vt_decoder_ensure_session(VdVtDecoder *dec) {
    if (dec->session && dec->format_desc) return true;

    CMVideoFormatDescriptionRef fmt = NULL;
    OSStatus st = -1;
    if (dec->is_hevc) {
        if (dec->vps.len == 0 || dec->sps.len == 0 || dec->pps.len == 0) return false;
        const uint8_t *ptrs[3] = {dec->vps.data, dec->sps.data, dec->pps.data};
        size_t sizes[3] = {dec->vps.len, dec->sps.len, dec->pps.len};
        st = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            kCFAllocatorDefault, 3, ptrs, sizes, 4, NULL, &fmt
        );
    } else {
        if (dec->sps.len == 0 || dec->pps.len == 0) return false;
        const uint8_t *ptrs[2] = {dec->sps.data, dec->pps.data};
        size_t sizes[2] = {dec->sps.len, dec->pps.len};
        st = CMVideoFormatDescriptionCreateFromH264ParameterSets(
            kCFAllocatorDefault, 2, ptrs, sizes, 4, &fmt
        );
    }
    if (st != noErr || !fmt) return false;

    // Choose Metal-native uncompressed IOSurface pixel format matching the bitstream's bit depth,
    // chroma subsampling, AND full-vs-studio range so 0..255 streams are never crushed to 16..235.
    bool full_range = false;
    CFTypeRef fr_ext = CMFormatDescriptionGetExtension(
        fmt, kCMFormatDescriptionExtension_FullRangeVideo
    );
    if (fr_ext && CFGetTypeID(fr_ext) == CFBooleanGetTypeID() && CFBooleanGetValue((CFBooleanRef)fr_ext)) {
        full_range = true;
    }
    int32_t pix_fmt = full_range
        ? kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    if (dec->zero_copy_mode && dec->is_hevc) {
        CFDictionaryRef atoms = (CFDictionaryRef)CMFormatDescriptionGetExtension(
            fmt, kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms
        );
        CFDataRef hvcc = atoms ? (CFDataRef)CFDictionaryGetValue(atoms, CFSTR("hvcC")) : NULL;
        if (hvcc && CFDataGetLength(hvcc) >= 19) {
            const uint8_t *b = CFDataGetBytePtr(hvcc);
            uint8_t profile_idc = b[1] & 0x1F;
            uint8_t chroma_fmt = b[16] & 0x03;        // 1=4:2:0, 2=4:2:2, 3=4:4:4
            uint8_t bit_depth_m8 = b[17] & 0x07;      // 0=8-bit, 2=10-bit
            if (chroma_fmt == 3) {
                pix_fmt = kCVPixelFormatType_32BGRA;  // Preserve full 4:4:4 chroma for Metal!
            } else if (bit_depth_m8 >= 2 || profile_idc == 2) {
                if (chroma_fmt == 2) {
                    pix_fmt = full_range
                        ? kCVPixelFormatType_422YpCbCr10BiPlanarFullRange
                        : kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange;
                } else {
                    pix_fmt = full_range
                        ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
                        : kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
                }
            }
        }
    }

    CFMutableDictionaryRef dst_attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 4, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFNumberRef pf_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &pix_fmt);
    CFDictionarySetValue(dst_attrs, kCVPixelBufferPixelFormatTypeKey, pf_num);
    CFRelease(pf_num);

    CFMutableDictionaryRef io_props = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFDictionarySetValue(dst_attrs, kCVPixelBufferIOSurfacePropertiesKey, io_props);
    CFRelease(io_props);
    CFDictionarySetValue(dst_attrs, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);

    CFMutableDictionaryRef dec_spec = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 2, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFDictionarySetValue(dec_spec, kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder, kCFBooleanTrue);
    CFDictionarySetValue(dec_spec, kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder, kCFBooleanTrue);

    VTDecompressionOutputCallbackRecord cb_rec = {vt_decode_output_cb, dec};
    st = VTDecompressionSessionCreate(
        kCFAllocatorDefault, fmt, dec_spec, dst_attrs, &cb_rec, &dec->session
    );
    if (st != noErr || !dec->session) {
        // Fallback if stream profile is not hardware-accelerated on this chip.
        CFDictionaryRemoveValue(dec_spec, kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder);
        st = VTDecompressionSessionCreate(
            kCFAllocatorDefault, fmt, dec_spec, dst_attrs, &cb_rec, &dec->session
        );
    }
    CFRelease(dec_spec);
    CFRelease(dst_attrs);

    if (st != noErr || !dec->session) {
        CFRelease(fmt);
        return false;
    }
    VTSessionSetProperty(dec->session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
    dec->format_desc = fmt;
    return true;
}

void *vd_vt_decoder_create(bool is_hevc) {
    VdVtDecoder *dec = (VdVtDecoder *)calloc(1, sizeof(VdVtDecoder));
    if (!dec) return NULL;
    dec->is_hevc = is_hevc;
    return dec;
}

static size_t find_start_code(const uint8_t *data, size_t len, size_t from, size_t *sc_len) {
    for (size_t i = from; i + 3 <= len; i++) {
        if (data[i] == 0x00 && data[i + 1] == 0x00) {
            if (data[i + 2] == 0x01) {
                *sc_len = 3;
                return i;
            }
            if (i + 4 <= len && data[i + 2] == 0x00 && data[i + 3] == 0x01) {
                *sc_len = 4;
                return i;
            }
        }
    }
    *sc_len = 0;
    return len;
}

static bool buf_equals(const VdByteBuf *b, const uint8_t *data, size_t len) {
    return b->len == len && (len == 0 || memcmp(b->data, data, len) == 0);
}

static bool vt_decoder_decode_core(
    VdVtDecoder *dec,
    const uint8_t *bitstream,
    size_t len,
    bool zero_copy
) {
    if (!dec || !bitstream || len < 4) return false;
    dec->decoded_ok = false;
    dec->zero_copy_mode = zero_copy;

    VdByteBuf avcc = {0};
    bool params_updated = false;

    size_t sc_len = 0;
    size_t pos = find_start_code(bitstream, len, 0, &sc_len);
    while (pos < len) {
        size_t nalu_start = pos + sc_len;
        size_t next_sc_len = 0;
        size_t next_pos = find_start_code(bitstream, len, nalu_start, &next_sc_len);
        size_t nalu_len = next_pos - nalu_start;

        if (nalu_len > 0) {
            const uint8_t *nalu = bitstream + nalu_start;
            bool skip_nalu = false;
            if (dec->is_hevc) {
                uint8_t nalu_type = (nalu[0] >> 1) & 0x3F;
                if (nalu_type == 32) {
                    if (!buf_equals(&dec->vps, nalu, nalu_len)) {
                        buf_reset(&dec->vps);
                        buf_append(&dec->vps, nalu, nalu_len);
                        params_updated = true;
                    }
                    skip_nalu = true;
                } else if (nalu_type == 33) {
                    if (!buf_equals(&dec->sps, nalu, nalu_len)) {
                        buf_reset(&dec->sps);
                        buf_append(&dec->sps, nalu, nalu_len);
                        params_updated = true;
                    }
                    skip_nalu = true;
                } else if (nalu_type == 34) {
                    if (!buf_equals(&dec->pps, nalu, nalu_len)) {
                        buf_reset(&dec->pps);
                        buf_append(&dec->pps, nalu, nalu_len);
                        params_updated = true;
                    }
                    skip_nalu = true;
                } else if (nalu_type == 35) {
                    skip_nalu = true;
                }
            } else {
                uint8_t nalu_type = nalu[0] & 0x1F;
                if (nalu_type == 7) {
                    if (!buf_equals(&dec->sps, nalu, nalu_len)) {
                        buf_reset(&dec->sps);
                        buf_append(&dec->sps, nalu, nalu_len);
                        params_updated = true;
                    }
                    skip_nalu = true;
                } else if (nalu_type == 8) {
                    if (!buf_equals(&dec->pps, nalu, nalu_len)) {
                        buf_reset(&dec->pps);
                        buf_append(&dec->pps, nalu, nalu_len);
                        params_updated = true;
                    }
                    skip_nalu = true;
                } else if (nalu_type == 9 || nalu_type == 10 || nalu_type == 11) {
                    skip_nalu = true;
                }
            }

            if (!skip_nalu) {
                uint32_t be_len = (uint32_t)nalu_len;
                uint8_t len_bytes[4] = {
                    (uint8_t)(be_len >> 24),
                    (uint8_t)(be_len >> 16),
                    (uint8_t)(be_len >> 8),
                    (uint8_t)(be_len & 0xFF)
                };
                buf_append(&avcc, len_bytes, 4);
                buf_append(&avcc, nalu, nalu_len);
            }
        }
        pos = next_pos;
        sc_len = next_sc_len;
    }

    if (params_updated && dec->session) {
        VTDecompressionSessionInvalidate(dec->session);
        CFRelease(dec->session);
        dec->session = NULL;
        if (dec->format_desc) {
            CFRelease(dec->format_desc);
            dec->format_desc = NULL;
        }
    }

    if (avcc.len == 0 || !vt_decoder_ensure_session(dec)) {
        buf_free(&avcc);
        return false;
    }

    CMBlockBufferRef block = NULL;
    OSStatus st = CMBlockBufferCreateWithMemoryBlock(
        kCFAllocatorDefault, avcc.data, avcc.len, kCFAllocatorNull, NULL, 0, avcc.len, 0, &block
    );
    if (st != noErr || !block) {
        buf_free(&avcc);
        return false;
    }

    CMSampleBufferRef sample = NULL;
    const size_t sample_sizes[1] = {avcc.len};
    st = CMSampleBufferCreateReady(
        kCFAllocatorDefault, block, dec->format_desc, 1, 0, NULL, 1, sample_sizes, &sample
    );
    if (st == noErr && sample) {
        VTDecodeInfoFlags info_flags = 0;
        st = VTDecompressionSessionDecodeFrame(dec->session, sample, 0, NULL, &info_flags);
        CFRelease(sample);
    }
    CFRelease(block);
    buf_free(&avcc);

    return (st == noErr && dec->decoded_ok);
}

bool vd_vt_decoder_decode_annexb(
    void *raw_dec,
    const uint8_t *bitstream,
    size_t len,
    const uint8_t **out_bgra,
    size_t *out_len,
    uint16_t *out_w,
    uint16_t *out_h,
    bool *out_full_range
) {
    if (!raw_dec || !out_bgra || !out_len || !out_w || !out_h || !out_full_range) return false;
    VdVtDecoder *dec = (VdVtDecoder *)raw_dec;
    if (!vt_decoder_decode_core(dec, bitstream, len, false)) return false;
    *out_bgra = dec->bgra_out.data;
    *out_len = dec->bgra_out.len;
    *out_w = dec->out_width;
    *out_h = dec->out_height;
    *out_full_range = dec->out_full_range;
    return true;
}

bool vd_vt_decoder_decode_zero_copy(
    void *raw_dec,
    const uint8_t *bitstream,
    size_t len,
    void **out_pb,
    uint16_t *out_w,
    uint16_t *out_h,
    uint8_t *out_pix_fmt,
    bool *out_full_range
) {
    if (!raw_dec || !out_pb || !out_w || !out_h || !out_pix_fmt || !out_full_range) return false;
    VdVtDecoder *dec = (VdVtDecoder *)raw_dec;
    if (!vt_decoder_decode_core(dec, bitstream, len, true) || !dec->out_pb) return false;
    *out_pb = (void *)dec->out_pb;
    dec->out_pb = NULL; // Transfer retained CVPixelBufferRef ownership to caller.
    *out_w = dec->out_width;
    *out_h = dec->out_height;
    *out_pix_fmt = dec->out_pix_fmt;
    *out_full_range = dec->out_full_range;
    return true;
}

void vd_vt_decoder_destroy(void *raw_dec) {
    if (!raw_dec) return;
    VdVtDecoder *dec = (VdVtDecoder *)raw_dec;
    if (dec->session) {
        VTDecompressionSessionInvalidate(dec->session);
        CFRelease(dec->session);
    }
    if (dec->format_desc) {
        CFRelease(dec->format_desc);
    }
    if (dec->out_pb) {
        CVPixelBufferRelease(dec->out_pb);
    }
    buf_free(&dec->vps);
    buf_free(&dec->sps);
    buf_free(&dec->pps);
    buf_free(&dec->bgra_out);
    free(dec);
}
