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

typedef void (*VdFrameCallback)(
    const uint8_t *bgra_data,
    uint32_t stride,
    uint16_t width,
    uint16_t height,
    uint64_t timestamp_ms,
    const VdDirtyRect *dirty_rects,
    uint32_t dirty_count,
    void *user_ctx
);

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

@interface VdStreamDelegate : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, assign) VdFrameCallback callback;
@property (nonatomic, assign) void *userCtx;
@end

@implementation VdStreamDelegate

- (void)stream:(SCStream *)stream
didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
        ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sampleBuffer)) {
        return;
    }

    // Check SCFrameStatus: skip idle frames for true zero-idle bitrate savings!
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = CFArrayGetValueAtIndex(attachments, 0);
        if (dict) {
            CFNumberRef statusNum = CFDictionaryGetValue(dict, (__bridge const void *)SCStreamFrameInfoStatus);
            if (statusNum) {
                NSInteger status = 0;
                CFNumberGetValue(statusNum, kCFNumberNSIntegerType, &status);
                if (status != SCFrameStatusComplete) {
                    return;
                }
            }
        }
    }

    CVImageBufferRef pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pixelBuffer) {
        return;
    }

    CVPixelBufferLockBaseAddress(pixelBuffer, kCVPixelBufferLock_ReadOnly);
    const uint8_t *base = (const uint8_t *)CVPixelBufferGetBaseAddress(pixelBuffer);
    size_t stride = CVPixelBufferGetBytesPerRow(pixelBuffer);
    size_t width = CVPixelBufferGetWidth(pixelBuffer);
    size_t height = CVPixelBufferGetHeight(pixelBuffer);

    if (base && width > 0 && height > 0 && self.callback) {
        CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
        uint64_t ts_ms = 0;
        if (CMTIME_IS_VALID(pts) && pts.timescale > 0) {
            ts_ms = (uint64_t)(CMTimeGetSeconds(pts) * 1000.0);
        }
        VdDirtyRect full_rect = {0, 0, (uint16_t)width, (uint16_t)height};
        self.callback(
            base,
            (uint32_t)stride,
            (uint16_t)width,
            (uint16_t)height,
            ts_ms,
            &full_rect,
            1,
            self.userCtx
        );
    }

    CVPixelBufferUnlockBaseAddress(pixelBuffer, kCVPixelBufferLock_ReadOnly);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    (void)error;
}

@end

typedef struct {
    SCStream *stream;
    VdStreamDelegate *delegate;
    dispatch_queue_t queue;
} VdCaptureHandle;

void *vd_mac_capture_start(
    uint32_t display_id,
    uint8_t target_fps,
    bool show_cursor,
    VdFrameCallback callback,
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

    // Physical pixel dimensions for crisp Retina capture (avoid blurry logical downscaling).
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

    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:targetDisplay excludingWindows:@[]];
    SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
    cfg.width = width;
    cfg.height = height;
    cfg.pixelFormat = kCVPixelFormatType_32BGRA;
    cfg.showsCursor = show_cursor ? YES : NO;
    cfg.queueDepth = 2; // Minimal latency
    uint8_t fps = target_fps > 0 ? target_fps : 60;
    cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);

    VdStreamDelegate *delegate = [[VdStreamDelegate alloc] init];
    delegate.callback = callback;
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
    handle->delegate = delegate;
    handle->queue = queue;
    return handle;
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
    handle->stream = nil;
    handle->delegate = nil;
    handle->queue = nil;
    free(handle);
}
