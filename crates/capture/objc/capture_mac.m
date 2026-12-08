#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreMedia/CoreMedia.h>
#import <AppKit/AppKit.h>

#include <stdint.h>
#include <stdbool.h>
#include <string.h>

typedef struct {
    uint32_t display_id;
    uint16_t width;
    uint16_t height;
    float scale_factor;
    bool is_primary;
} VdDisplayInfo;

typedef struct {
    uint16_t x;
    uint16_t y;
    uint16_t width;
    uint16_t height;
} VdDirtyRect;

// Zero-copy callback: transfers a `CFRetain`ed `CVPixelBufferRef` directly to Rust/VideoToolbox!
// `fmt_code`: 0 = BGRA8, 1 = NV12 (8-bit), 2 = P010 (10-bit).
typedef void (*VdPixelBufferCallback)(
    void *retained_pixel_buffer,
    uint8_t fmt_code,
    uint32_t stride,
    uint16_t width,
    uint16_t height,
    uint64_t timestamp_ms,
    const VdDirtyRect *dirty_rects,
    uint32_t dirty_count,
    void *user_ctx
);

typedef void (*VdCaptureStopCallback)(void *user_ctx);

void vd_mac_pixelbuffer_retain(void *pb) {
    if (pb) {
        CFRetain((CVPixelBufferRef)pb);
    }
}

void vd_mac_pixelbuffer_release(void *pb) {
    if (pb) {
        CFRelease((CVPixelBufferRef)pb);
    }
}

bool vd_mac_has_screen_permission(void) {
    return CGPreflightScreenCaptureAccess();
}

bool vd_mac_request_screen_permission(void) {
    return CGRequestScreenCaptureAccess();
}

uint32_t vd_mac_enumerate_displays(VdDisplayInfo *out_list, uint32_t max_count) {
    if (!out_list || max_count == 0) {
        return 0;
    }
    CGDirectDisplayID ids[16];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(16, ids, &count) != kCGErrorSuccess) {
        return 0;
    }
    uint32_t written = 0;
    CGDirectDisplayID main_id = CGMainDisplayID();
    for (uint32_t i = 0; i < count && written < max_count; i++) {
        CGDirectDisplayID did = ids[i];
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(did);
        uint16_t px_w = (uint16_t)CGDisplayPixelsWide(did);
        uint16_t px_h = (uint16_t)CGDisplayPixelsHigh(did);
        float scale = 1.0f;
        if (mode) {
            size_t real_w = CGDisplayModeGetPixelWidth(mode);
            size_t real_h = CGDisplayModeGetPixelHeight(mode);
            if (real_w > 0 && real_h > 0 && px_w > 0) {
                scale = (float)real_w / (float)px_w;
                px_w = (uint16_t)real_w;
                px_h = (uint16_t)real_h;
            }
            CGDisplayModeRelease(mode);
        }
        out_list[written].display_id = did;
        out_list[written].width = px_w;
        out_list[written].height = px_h;
        out_list[written].scale_factor = scale;
        out_list[written].is_primary = (did == main_id);
        written++;
    }
    return written;
}

/// Reads the current system cursor RGBA bitmap + hotspot when AppKit is active.
/// Returns false cleanly in headless/CLI contexts where `NSApp` is unavailable.
bool vd_mac_capture_cursor(
    uint8_t *out_rgba,
    size_t rgba_cap,
    uint16_t *out_w,
    uint16_t *out_h,
    uint16_t *out_hx,
    uint16_t *out_hy,
    bool *out_visible
) {
    if (!out_rgba || !out_w || !out_h || !out_hx || !out_hy || !out_visible) {
        return false;
    }
    if (!NSApp) {
        return false;
    }
    @autoreleasepool {
        @try {
            *out_visible = CGCursorIsVisible() ? true : false;
            if (!*out_visible) {
                *out_w = 0;
                *out_h = 0;
                *out_hx = 0;
                *out_hy = 0;
                return true;
            }
            NSCursor *cursor = [NSCursor currentSystemCursor];
            if (!cursor) {
                return false;
            }
            NSImage *img = [cursor image];
            if (!img) {
                return false;
            }
            NSSize ptSize = [img size];
            if (ptSize.width <= 0.0 || ptSize.height <= 0.0) {
                return false;
            }
            NSRect rect = NSMakeRect(0, 0, ptSize.width, ptSize.height);
            CGImageRef cgImg = [img CGImageForProposedRect:&rect context:nil hints:nil];
            if (!cgImg) {
                return false;
            }
            size_t pw = CGImageGetWidth(cgImg);
            size_t ph = CGImageGetHeight(cgImg);
            if (pw == 0 || ph == 0 || pw > 128 || ph > 128) {
                return false;
            }
            size_t needed = pw * ph * 4;
            if (needed > rgba_cap) {
                return false;
            }
            memset(out_rgba, 0, needed);
            CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
            if (!cs) {
                return false;
            }
            // Render into premultiplied RGBA8, then un-premultiply into non-premultiplied RGBA8
            // expected by `CursorUpdate` across both macOS and Windows viewers.
            CGContextRef ctx = CGBitmapContextCreate(
                out_rgba,
                pw,
                ph,
                8,
                pw * 4,
                cs,
                kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
            );
            CGColorSpaceRelease(cs);
            if (!ctx) {
                return false;
            }
            CGContextDrawImage(ctx, CGRectMake(0, 0, (CGFloat)pw, (CGFloat)ph), cgImg);
            CGContextRelease(ctx);

            for (size_t i = 0; i < pw * ph; i++) {
                uint8_t a = out_rgba[i * 4 + 3];
                if (a > 0 && a < 255) {
                    out_rgba[i * 4 + 0] = (uint8_t)(((uint32_t)out_rgba[i * 4 + 0] * 255 + a / 2) / a);
                    out_rgba[i * 4 + 1] = (uint8_t)(((uint32_t)out_rgba[i * 4 + 1] * 255 + a / 2) / a);
                    out_rgba[i * 4 + 2] = (uint8_t)(((uint32_t)out_rgba[i * 4 + 2] * 255 + a / 2) / a);
                }
            }

            NSPoint hot = [cursor hotSpot];
            double sx = (double)pw / ptSize.width;
            double sy = (double)ph / ptSize.height;
            double hx = hot.x * sx;
            double hy = hot.y * sy;
            if (hx < 0.0) hx = 0.0;
            if (hy < 0.0) hy = 0.0;
            if (hx >= (double)pw) hx = (double)(pw - 1);
            if (hy >= (double)ph) hy = (double)(ph - 1);

            *out_w = (uint16_t)pw;
            *out_h = (uint16_t)ph;
            *out_hx = (uint16_t)hx;
            *out_hy = (uint16_t)hy;
            return true;
        } @catch (NSException *ex) {
            (void)ex;
            return false;
        }
    }
}

bool vd_mac_cursor_capture_available(void) {
    return NSApp != nil;
}

@interface VdStreamDelegate : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, assign) VdPixelBufferCallback callback;
@property (nonatomic, assign) VdCaptureStopCallback onStop;
@property (nonatomic, assign) void *userCtx;
@end

@implementation VdStreamDelegate

- (void)stream:(SCStream *)stream
didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
        ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sampleBuffer)) {
        return;
    }

    VdDirtyRect rects[64];
    uint32_t dirty_count = 0;
    float content_scale = 1.0f;

    // 1. Check SCFrameStatus (true zero-idle!) and extract real SCStreamFrameInfoDirtyRects!
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    CFDictionaryRef dict = NULL;
    if (attachments && CFArrayGetCount(attachments) > 0) {
        dict = CFArrayGetValueAtIndex(attachments, 0);
        if (dict) {
            CFNumberRef statusNum = CFDictionaryGetValue(dict, (__bridge const void *)SCStreamFrameInfoStatus);
            if (statusNum) {
                NSInteger status = 0;
                CFNumberGetValue(statusNum, kCFNumberNSIntegerType, &status);
                if (status != SCFrameStatusComplete) {
                    return;
                }
            }
            CFNumberRef scaleNum = CFDictionaryGetValue(dict, (__bridge const void *)SCStreamFrameInfoContentScale);
            if (scaleNum) {
                CFNumberGetValue(scaleNum, kCFNumberFloatType, &content_scale);
                if (content_scale <= 0.0f) content_scale = 1.0f;
            }
        }
    }

    CVImageBufferRef pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pixelBuffer || !self.callback) {
        return;
    }

    size_t width = CVPixelBufferGetWidth(pixelBuffer);
    size_t height = CVPixelBufferGetHeight(pixelBuffer);
    if (width == 0 || height == 0) {
        return;
    }

    // Parse real dirty rectangles from ScreenCaptureKit so VFR drops cleanly on tiny edits (typing/cursor)!
    if (dict) {
        CFArrayRef dirtyArr = CFDictionaryGetValue(dict, (__bridge const void *)SCStreamFrameInfoDirtyRects);
        if (dirtyArr && CFGetTypeID(dirtyArr) == CFArrayGetTypeID()) {
            CFIndex cnt = CFArrayGetCount(dirtyArr);
            for (CFIndex i = 0; i < cnt && dirty_count < 64; i++) {
                CFDictionaryRef rDict = CFArrayGetValueAtIndex(dirtyArr, i);
                CGRect r = CGRectZero;
                if (rDict && CFGetTypeID(rDict) == CFDictionaryGetTypeID() &&
                    CGRectMakeWithDictionaryRepresentation(rDict, &r)) {
                    if (r.size.width <= 0.0 || r.size.height <= 0.0) {
                        continue;
                    }
                    double rx = r.origin.x < 0.0 ? 0.0 : r.origin.x;
                    double ry = r.origin.y < 0.0 ? 0.0 : r.origin.y;
                    double rw = r.size.width;
                    double rh = r.size.height;
                    if (rx >= (double)width || ry >= (double)height) {
                        continue;
                    }
                    if (rx + rw > (double)width) rw = (double)width - rx;
                    if (ry + rh > (double)height) rh = (double)height - ry;
                    rects[dirty_count].x = (uint16_t)rx;
                    rects[dirty_count].y = (uint16_t)ry;
                    rects[dirty_count].width = (uint16_t)rw;
                    rects[dirty_count].height = (uint16_t)rh;
                    dirty_count++;
                }
            }
        }
    }
    if (dirty_count == 0) {
        rects[0].x = 0;
        rects[0].y = 0;
        rects[0].width = (uint16_t)width;
        rects[0].height = (uint16_t)height;
        dirty_count = 1;
    }

    OSType pixFmt = CVPixelBufferGetPixelFormatType(pixelBuffer);
    uint8_t fmt_code = 0; // 0 = BGRA8, 1 = NV12, 2 = P010
    if (pixFmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
        pixFmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange) {
        fmt_code = 2;
    } else if (pixFmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
               pixFmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) {
        fmt_code = 1;
    }
    size_t stride = (fmt_code != 0)
        ? CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 0)
        : CVPixelBufferGetBytesPerRow(pixelBuffer);

    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
    uint64_t ts_ms = 0;
    if (CMTIME_IS_VALID(pts) && pts.timescale > 0) {
        ts_ms = (uint64_t)(CMTimeGetSeconds(pts) * 1000.0);
    }

    // Zero-copy handoff: CFRetain the IOSurface-backed CVPixelBuffer; Rust owns matching CFRelease!
    CFRetain(pixelBuffer);
    self.callback(
        (void *)pixelBuffer,
        fmt_code,
        (uint32_t)stride,
        (uint16_t)width,
        (uint16_t)height,
        ts_ms,
        rects,
        dirty_count,
        self.userCtx
    );
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    (void)error;
    if (self.onStop) {
        self.onStop(self.userCtx);
    }
}

@end

typedef struct {
    SCStream *stream;
    SCStreamConfiguration *config;
    VdStreamDelegate *delegate;
    dispatch_queue_t queue;
} VdCaptureHandle;

void *vd_mac_capture_start(
    uint32_t display_id,
    uint8_t target_fps,
    bool show_cursor,
    uint8_t pixel_format_mode,
    bool full_range,
    uint16_t max_width,
    uint16_t max_height,
    VdPixelBufferCallback callback,
    VdCaptureStopCallback on_stop,
    void *user_ctx
) {
    if (!callback) {
        return NULL;
    }

    __block SCShareableContent *content = nil;
    __block NSError *contentErr = nil;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);

    [SCShareableContent getShareableContentWithCompletionHandler:^(SCShareableContent *c, NSError *err) {
        content = c;
        contentErr = err;
        dispatch_semaphore_signal(sem);
    }];

    if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC)) != 0 || contentErr || !content) {
        return NULL;
    }

    SCDisplay *targetDisplay = nil;
    for (SCDisplay *d in content.displays) {
        if (display_id == 0 || d.displayID == display_id) {
            targetDisplay = d;
            break;
        }
    }
    if (!targetDisplay) {
        return NULL;
    }

    // Physical pixel dimensions for razor-sharp Retina/4K capture.
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(targetDisplay.displayID);
    size_t width = (size_t)targetDisplay.width;
    size_t height = (size_t)targetDisplay.height;
    if (mode) {
        size_t pw = CGDisplayModeGetPixelWidth(mode);
        size_t ph = CGDisplayModeGetPixelHeight(mode);
        if (pw > 0 && ph > 0) {
            width = pw;
            height = ph;
        }
        CGDisplayModeRelease(mode);
    }

    // Respect optional negotiated ceiling (e.g. cap 6K Retina to 4K on GPU without CPU scaling).
    if (max_width > 0 && max_height > 0 && (width > max_width || height > max_height)) {
        double sx = (double)max_width / (double)width;
        double sy = (double)max_height / (double)height;
        double s = sx < sy ? sx : sy;
        width = ((size_t)(width * s)) & ~(size_t)1;
        height = ((size_t)(height * s)) & ~(size_t)1;
    }
    width = (width & ~(size_t)1);
    height = (height & ~(size_t)1);
    if (width < 16) width = 16;
    if (height < 16) height = 16;

    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:targetDisplay excludingWindows:@[]];
    SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
    cfg.width = width;
    cfg.height = height;
    // Native hardware NV12 / 10-bit P010 / BGRA8 IOSurface skips GPU->CPU readback!
    if (pixel_format_mode == 2) {
        cfg.pixelFormat = full_range
            ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
            : kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
    } else if (pixel_format_mode == 1) {
        cfg.pixelFormat = full_range
            ? kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    } else {
        cfg.pixelFormat = kCVPixelFormatType_32BGRA;
    }
    cfg.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
    // Only hide the OS cursor in captured pixels when AppKit hardware cursor extraction is live.
    cfg.showsCursor = (show_cursor || !vd_mac_cursor_capture_available()) ? YES : NO;
    cfg.queueDepth = 3; // Headroom for 120Hz ProMotion without stalling display pipeline
    uint8_t fps = target_fps > 0 ? target_fps : 60;
    cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);

    VdStreamDelegate *delegate = [[VdStreamDelegate alloc] init];
    delegate.callback = callback;
    delegate.onStop = on_stop;
    delegate.userCtx = user_ctx;

    SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:delegate];
    dispatch_queue_t queue = dispatch_queue_create("com.velodesk.capture", DISPATCH_QUEUE_SERIAL);
    NSError *addErr = nil;
    if (![stream addStreamOutput:delegate type:SCStreamOutputTypeScreen sampleHandlerQueue:queue error:&addErr] || addErr) {
        return NULL;
    }

    __block NSError *startErr = nil;
    dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
    [stream startCaptureWithCompletionHandler:^(NSError *err) {
        startErr = err;
        dispatch_semaphore_signal(startSem);
    }];

    if (dispatch_semaphore_wait(startSem, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC)) != 0 || startErr) {
        return NULL;
    }

    VdCaptureHandle *handle = (VdCaptureHandle *)calloc(1, sizeof(VdCaptureHandle));
    handle->stream = stream;
    handle->config = cfg;
    handle->delegate = delegate;
    handle->queue = queue;
    return handle;
}

bool vd_mac_capture_update_config(
    void *raw_handle,
    uint16_t width,
    uint16_t height,
    uint8_t target_fps
) {
    if (!raw_handle) return false;
    VdCaptureHandle *handle = (VdCaptureHandle *)raw_handle;
    if (!handle->stream || !handle->config) return false;

    if (width >= 16 && height >= 16) {
        handle->config.width = (size_t)(width & ~(uint16_t)1);
        handle->config.height = (size_t)(height & ~(uint16_t)1);
    }
    if (target_fps > 0) {
        handle->config.minimumFrameInterval = CMTimeMake(1, (int32_t)target_fps);
    }

    __block NSError *updErr = nil;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    [handle->stream updateConfiguration:handle->config completionHandler:^(NSError *err) {
        updErr = err;
        dispatch_semaphore_signal(sem);
    }];
    return dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 1 * NSEC_PER_SEC)) == 0 && !updErr;
}

void vd_mac_capture_stop(void *raw_handle) {
    if (!raw_handle) {
        return;
    }
    VdCaptureHandle *handle = (VdCaptureHandle *)raw_handle;
    if (handle->stream) {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [handle->stream stopCaptureWithCompletionHandler:^(NSError *err) {
            (void)err;
            dispatch_semaphore_signal(sem);
        }];
        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
    }
    if (handle->delegate) {
        handle->delegate.callback = NULL;
        handle->delegate.onStop = NULL;
    }
    handle->stream = nil;
    handle->config = nil;
    handle->delegate = nil;
    handle->queue = nil;
    free(handle);
}
