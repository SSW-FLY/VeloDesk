#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>

#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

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
    double start_time_sec;
    double last_pts_sec;
    bool has_pts;
    VdByteBuf out_buf;
    bool last_is_keyframe;
} VdVtEncoder;

static void vt_apply_rate_limits(VTCompressionSessionRef session, uint32_t bitrate_bps) {
    int32_t br = (int32_t)bitrate_bps;
    CFNumberRef br_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &br);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, br_num);
    CFRelease(br_num);
}

static void vt_encode_output_cb(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    (void)sourceFrameRefCon;
    (void)infoFlags;
    if (status != noErr || !sampleBuffer || !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }
    VdVtEncoder *enc = (VdVtEncoder *)outputCallbackRefCon;
    buf_reset(&enc->out_buf);

    bool is_keyframe = true;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = CFArrayGetValueAtIndex(attachments, 0);
        if (dict && CFDictionaryContainsKey(dict, kCMSampleAttachmentKey_NotSync)) {
            is_keyframe = false;
        }
    }
    enc->last_is_keyframe = is_keyframe;

    // Prepend Annex-B VPS/SPS/PPS before every IDR keyframe so any macOS/Windows decoder starts cleanly.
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

    // Convert HVCC/AVCC 4-byte length-prefixed NALUs into universal Annex-B NALUs.
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sampleBuffer);
    if (!block) return;
    size_t total_len = 0;
    char *data_ptr = NULL;
    if (CMBlockBufferGetDataPointer(block, 0, NULL, &total_len, &data_ptr) != noErr || !data_ptr) {
        return;
    }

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

void *vd_vt_encoder_create(uint16_t width, uint16_t height, uint32_t bitrate_bps, uint8_t fps, bool use_hevc) {
    VdVtEncoder *enc = (VdVtEncoder *)calloc(1, sizeof(VdVtEncoder));
    if (!enc) return NULL;
    enc->width = width;
    enc->height = height;
    enc->is_hevc = use_hevc;

    CMVideoCodecType codec = use_hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
    CFMutableDictionaryRef spec = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 2, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    CFDictionarySetValue(spec, kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder, kCFBooleanTrue);

    OSStatus st = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        (int32_t)width,
        (int32_t)height,
        codec,
        spec,
        NULL,
        NULL,
        vt_encode_output_cb,
        enc,
        &enc->session
    );
    CFRelease(spec);

    if (st != noErr || !enc->session) {
        free(enc);
        return NULL;
    }

    // Ultra-low-latency real-time tuning: ZERO B-frame reordering!
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);

    // Long desktop GOP (15s) avoids wasteful periodic IDR bandwidth spikes over Relay links;
    // receiver NACK/KeyframeReq still triggers instant IDR whenever recovery is needed.
    int32_t max_kf = (int32_t)(fps > 0 ? fps * 15 : 900);
    CFNumberRef kf_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &max_kf);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_MaxKeyFrameInterval, kf_num);
    CFRelease(kf_num);

    int32_t fps_val = (int32_t)(fps > 0 ? fps : 60);
    CFNumberRef fps_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &fps_val);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_ExpectedFrameRate, fps_num);
    CFRelease(fps_num);

    vt_apply_rate_limits(enc->session, bitrate_bps);
    enc->start_time_sec = CFAbsoluteTimeGetCurrent();
    enc->has_pts = false;

    VTCompressionSessionPrepareToEncodeFrames(enc->session);
    return enc;
}

void vd_vt_encoder_set_bitrate(void *raw_enc, uint32_t bitrate_bps) {
    if (!raw_enc) return;
    VdVtEncoder *enc = (VdVtEncoder *)raw_enc;
    vt_apply_rate_limits(enc->session, bitrate_bps);
}

bool vd_vt_encoder_encode_bgra(
    void *raw_enc,
    const uint8_t *bgra,
    uint32_t stride,
    bool force_keyframe,
    const uint8_t **out_ptr,
    size_t *out_len,
    bool *out_is_keyframe
) {
    if (!raw_enc || !bgra || !out_ptr || !out_len || !out_is_keyframe) return false;
    VdVtEncoder *enc = (VdVtEncoder *)raw_enc;
    buf_reset(&enc->out_buf);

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

    CFMutableDictionaryRef props = NULL;
    if (force_keyframe) {
        props = CFDictionaryCreateMutable(
            kCFAllocatorDefault, 1, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
        );
        CFDictionarySetValue(props, kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue);
    }

    double now_sec = CFAbsoluteTimeGetCurrent() - enc->start_time_sec;
    double pts_sec = 0.0;
    if (enc->has_pts) {
        double delta = now_sec - enc->last_pts_sec;
        if (delta < 0.008) delta = 0.008;
        if (delta > 0.5) delta = 0.5;
        pts_sec = enc->last_pts_sec + delta;
    }
    enc->last_pts_sec = pts_sec;
    enc->has_pts = true;
    CMTime pts = CMTimeMakeWithSeconds(pts_sec, 90000);
    OSStatus st = VTCompressionSessionEncodeFrame(enc->session, pb, pts, kCMTimeInvalid, props, NULL, NULL);
    if (props) CFRelease(props);
    if (st == noErr) {
        VTCompressionSessionCompleteFrames(enc->session, pts);
    }
    CVPixelBufferRelease(pb);

    if (st != noErr || enc->out_buf.len == 0) {
        return false;
    }
    *out_ptr = enc->out_buf.data;
    *out_len = enc->out_buf.len;
    *out_is_keyframe = enc->last_is_keyframe;
    return true;
}

void vd_vt_encoder_destroy(void *raw_enc) {
    if (!raw_enc) return;
    VdVtEncoder *enc = (VdVtEncoder *)raw_enc;
    if (enc->session) {
        VTCompressionSessionInvalidate(enc->session);
        CFRelease(enc->session);
    }
    buf_free(&enc->out_buf);
    free(enc);
}

// ======================= HARDWARE DECODER (VideoToolbox) =======================

typedef struct {
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef format_desc;
    bool is_hevc;
    uint16_t out_width;
    uint16_t out_height;
    VdByteBuf vps;
    VdByteBuf sps;
    VdByteBuf pps;
    VdByteBuf bgra_out;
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

    CVPixelBufferLockBaseAddress(imageBuffer, kCVPixelBufferLock_ReadOnly);
    size_t w = CVPixelBufferGetWidth(imageBuffer);
    size_t h = CVPixelBufferGetHeight(imageBuffer);

    buf_reset(&dec->bgra_out);
    if (w > 0 && h > 0 && CVPixelBufferIsPlanar(imageBuffer) && CVPixelBufferGetPlaneCount(imageBuffer) >= 2) {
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

    CFMutableDictionaryRef dst_attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 2, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    // Request native bi-planar NV12 (420v) output: skips VideoToolbox YUV->BGRA conversion and cuts
    // viewer IPC + GPU texture upload traffic by 62.5% (2K drops from 14.75 MB -> 5.5 MB/frame)!
    int32_t pix_fmt = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    CFNumberRef pf_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &pix_fmt);
    CFDictionarySetValue(dst_attrs, kCVPixelBufferPixelFormatTypeKey, pf_num);
    CFRelease(pf_num);

    VTDecompressionOutputCallbackRecord cb_rec = {vt_decode_output_cb, dec};
    st = VTDecompressionSessionCreate(
        kCFAllocatorDefault, fmt, NULL, dst_attrs, &cb_rec, &dec->session
    );
    CFRelease(dst_attrs);

    if (st != noErr || !dec->session) {
        CFRelease(fmt);
        return false;
    }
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

bool vd_vt_decoder_decode_annexb(
    void *raw_dec,
    const uint8_t *bitstream,
    size_t len,
    const uint8_t **out_bgra,
    size_t *out_len,
    uint16_t *out_w,
    uint16_t *out_h
) {
    if (!raw_dec || !bitstream || len < 4) return false;
    VdVtDecoder *dec = (VdVtDecoder *)raw_dec;
    dec->decoded_ok = false;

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
                    skip_nalu = true; // HEVC AUD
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
                    skip_nalu = true; // H.264 AUD / EOS / EOB (common in Windows Media Foundation)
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
        // flags = 0 -> synchronous immediate zero-buffer decode!
        VTDecodeInfoFlags info_flags = 0;
        st = VTDecompressionSessionDecodeFrame(dec->session, sample, 0, NULL, &info_flags);
        CFRelease(sample);
    }
    CFRelease(block);
    buf_free(&avcc);

    if (st != noErr || !dec->decoded_ok) {
        return false;
    }
    *out_bgra = dec->bgra_out.data;
    *out_len = dec->bgra_out.len;
    *out_w = dec->out_width;
    *out_h = dec->out_height;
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
    buf_free(&dec->vps);
    buf_free(&dec->sps);
    buf_free(&dec->pps);
    buf_free(&dec->bgra_out);
    free(dec);
}
