#import <AppKit/AppKit.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <QuartzCore/CAMetalLayer.h>
#import <WebKit/WebKit.h>
#include <math.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

// ============================================================================
// Embedded Metal Shading Language (MSL) — Zero-Copy NV12 BT.709 + AMD CAS
// ============================================================================

static NSString *const kVdMetalShaderSource = @R"MSL(
#include <metal_stdlib>
using namespace metal;

struct VdUniforms {
    float4 contentRect;   // xy = normalized offset, zw = normalized size (object-fit: contain)
    float2 invVideoSize;  // (1.0 / videoWidth, 1.0 / videoHeight)
    float  casSharpness;  // 0.0 = off, 0.45 = crisp desktop default, 1.0 = max
    uint   pixelFormat;   // 0=NV12_Studio, 1=BGRA8, 2=P010_Studio, 3=NV12_Full, 4=P010_Full
    float2 videoSize;     // (videoWidth, videoHeight)
    float2 contentPxSize; // (contentRect.z * targetW, contentRect.w * targetH)
};

struct VertexOut {
    float4 position [[position]];
    float2 uv;
};

vertex VertexOut vd_fullscreen_vs(uint vid [[vertex_id]]) {
    // Single oversized fullscreen triangle (0 vertex buffers!)
    float2 pos = float2((vid == 1) ? 3.0 : -1.0, (vid == 2) ? -3.0 : 1.0);
    VertexOut out;
    out.position = float4(pos, 0.0, 1.0);
    out.uv = float2((pos.x + 1.0) * 0.5, (1.0 - pos.y) * 0.5);
    return out;
}

inline float3 yuv_bt709_to_rgb(float y, float2 uv) {
    float r = y + 1.5748 * uv.y;
    float g = y - 0.18732427 * uv.x - 0.46812427 * uv.y;
    float b = y + 1.8556 * uv.x;
    return clamp(float3(r, g, b), 0.0, 1.0);
}

inline float3 sample_video_rgb(
    float2 vuv,
    texture2d<float, access::sample> texY,
    texture2d<float, access::sample> texUV,
    sampler samp,
    uint pixelFormat
) {
    if (pixelFormat == 1u) {
        return texY.sample(samp, vuv).rgb;
    }
    float rawY = texY.sample(samp, vuv).r;
    float2 rawUV = texUV.sample(samp, vuv).rg;
    float y;
    float2 uv;
    if (pixelFormat == 2u) {
        // 10-bit P010 Studio (64..940 Y, 64..960 UV shifted left 6 bits in R16/RG16 UNORM)
        y = (rawY - 0.062500954) * 1.16893194;
        uv = (rawUV - float2(0.50000763)) * 1.14283970;
    } else if (pixelFormat == 3u) {
        // 8-bit NV12 Full Range (0..255)
        y = rawY;
        uv = rawUV - float2(0.50196078);
    } else if (pixelFormat == 4u) {
        // 10-bit P010 Full Range (0..1023 shifted left 6 bits -> max 65472/65535)
        y = rawY * 1.00096224;
        uv = (rawUV - float2(0.50000763)) * 1.00096224;
    } else {
        // 8-bit NV12 Studio (16..235 Y, 16..240 UV)
        y = (rawY - 0.06274510) * 1.16438356;
        uv = (rawUV - float2(0.50196078)) * 1.13839286;
    }
    return yuv_bt709_to_rgb(y, uv);
}

// 5-tap hardware-bilinear Catmull-Rom bicubic filter (preserves crisp text edges when scaling).
inline float3 sample_catmull_rom(
    float2 vuv,
    texture2d<float, access::sample> texY,
    texture2d<float, access::sample> texUV,
    sampler samp,
    constant VdUniforms &u
) {
    float2 samplePos = vuv * u.videoSize;
    float2 texPos1 = floor(samplePos - 0.5) + 0.5;
    float2 f = samplePos - texPos1;
    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);
    float2 w12 = w1 + w2;
    float2 offset12 = w2 / max(w12, float2(1e-5));

    float2 tc0 = (texPos1 - 1.0) * u.invVideoSize;
    float2 tc3 = (texPos1 + 2.0) * u.invVideoSize;
    float2 tc12 = (texPos1 + offset12) * u.invVideoSize;

    float3 sum =
        sample_video_rgb(float2(tc12.x, tc0.y),  texY, texUV, samp, u.pixelFormat) * (w12.x * w0.y) +
        sample_video_rgb(float2(tc0.x,  tc12.y), texY, texUV, samp, u.pixelFormat) * (w0.x  * w12.y) +
        sample_video_rgb(float2(tc12.x, tc12.y), texY, texUV, samp, u.pixelFormat) * (w12.x * w12.y) +
        sample_video_rgb(float2(tc3.x,  tc12.y), texY, texUV, samp, u.pixelFormat) * (w3.x  * w12.y) +
        sample_video_rgb(float2(tc12.x, tc3.y),  texY, texUV, samp, u.pixelFormat) * (w12.x * w3.y);
    float wSum = w12.x * w0.y + w0.x * w12.y + w12.x * w12.y + w3.x * w12.y + w12.x * w3.y;
    return clamp(sum / max(wSum, 1e-5), 0.0, 1.0);
}

inline float3 apply_ign_dither(float3 rgb, float2 fragXY) {
    float ign = fract(52.9829189 * fract(dot(fragXY, float2(0.06711056, 0.00583715))));
    return clamp(rgb + float3((ign - 0.5) / 255.0), 0.0, 1.0);
}

fragment float4 vd_video_cas_fs(
    VertexOut in [[stage_in]],
    constant VdUniforms &u [[buffer(0)]],
    texture2d<float, access::sample> texY [[texture(0)]],
    texture2d<float, access::sample> texUV [[texture(1)]]
) {
    constexpr sampler linSampler(coord::normalized, address::clamp_to_edge, filter::linear);

    float2 vuv = (in.uv - u.contentRect.xy) / max(u.contentRect.zw, float2(1e-5));
    if (vuv.x < 0.0 || vuv.x > 1.0 || vuv.y < 0.0 || vuv.y > 1.0) {
        return float4(0.0, 0.0, 0.0, 1.0);
    }

    bool isScaled = (fabs(u.contentPxSize.x - u.videoSize.x) > 1.5)
                 || (fabs(u.contentPxSize.y - u.videoSize.y) > 1.5);
    float3 e = isScaled
        ? sample_catmull_rom(vuv, texY, texUV, linSampler, u)
        : sample_video_rgb(vuv, texY, texUV, linSampler, u.pixelFormat);

    float3 outRgb = e;
    if (u.casSharpness > 0.01) {
        // AMD FidelityFX CAS (Contrast Adaptive Sharpening) 5-tap single-pass filter.
        float2 dx = float2(u.invVideoSize.x, 0.0);
        float2 dy = float2(0.0, u.invVideoSize.y);
        float3 b = sample_video_rgb(vuv - dy, texY, texUV, linSampler, u.pixelFormat);
        float3 d = sample_video_rgb(vuv - dx, texY, texUV, linSampler, u.pixelFormat);
        float3 f = sample_video_rgb(vuv + dx, texY, texUV, linSampler, u.pixelFormat);
        float3 h = sample_video_rgb(vuv + dy, texY, texUV, linSampler, u.pixelFormat);

        float3 mn = min(min(min(b, d), min(f, h)), e);
        float3 mx = max(max(max(b, d), max(f, h)), e);
        float3 amp = clamp(min(mn, 1.0 - mx) / max(mx, float3(1e-5)), 0.0, 1.0);
        float effSharp = isScaled ? (u.casSharpness * 0.65) : u.casSharpness;
        float peak = -1.0 / mix(8.0, 5.0, clamp(effSharp, 0.0, 1.0));
        float3 w = sqrt(amp) * peak;

        outRgb = clamp((e + (b + d + f + h) * w) / (1.0 + 4.0 * w), 0.0, 1.0);
    }

    if (u.pixelFormat != 1u || isScaled || u.casSharpness > 0.01) {
        outRgb = apply_ign_dither(outRgb, in.position.xy);
    }
    return float4(outRgb, 1.0);
}
)MSL";

typedef struct {
    float contentRect[4];
    float invVideoSize[2];
    float casSharpness;
    uint32_t pixelFormat;
    float videoSize[2];
    float contentPxSize[2];
} VdUniforms;

// Native input event kinds sent directly from NSEvent local monitor into Rust (<0.05ms, 0 JS IPC!)
enum {
    VD_INPUT_MOUSE_ABS = 1,
    VD_INPUT_MOUSE_BTN = 2,
    VD_INPUT_MOUSE_WHEEL = 3,
    VD_INPUT_KEY = 4,
};

typedef void (*VdMacInputCallback)(
    uint32_t kind,
    uint32_t a,
    uint32_t b,
    int32_t c,
    uint8_t flags,
    void *ctx
);

static inline void vd_run_on_main_sync(dispatch_block_t block) {
    if ([NSThread isMainThread]) {
        block();
    } else {
        dispatch_sync(dispatch_get_main_queue(), block);
    }
}

static uint32_t mac_keycode_to_hid(uint16_t kc) {
    switch (kc) {
        case 0x00: return 0x04; // A
        case 0x0B: return 0x05; // B
        case 0x08: return 0x06; // C
        case 0x02: return 0x07; // D
        case 0x0E: return 0x08; // E
        case 0x03: return 0x09; // F
        case 0x05: return 0x0A; // G
        case 0x04: return 0x0B; // H
        case 0x22: return 0x0C; // I
        case 0x26: return 0x0D; // J
        case 0x28: return 0x0E; // K
        case 0x25: return 0x0F; // L
        case 0x2E: return 0x10; // M
        case 0x2D: return 0x11; // N
        case 0x1F: return 0x12; // O
        case 0x23: return 0x13; // P
        case 0x0C: return 0x14; // Q
        case 0x0F: return 0x15; // R
        case 0x01: return 0x16; // S
        case 0x11: return 0x17; // T
        case 0x20: return 0x18; // U
        case 0x09: return 0x19; // V
        case 0x0D: return 0x1A; // W
        case 0x07: return 0x1B; // X
        case 0x10: return 0x1C; // Y
        case 0x06: return 0x1D; // Z
        case 0x12: return 0x1E; // 1
        case 0x13: return 0x1F; // 2
        case 0x14: return 0x20; // 3
        case 0x15: return 0x21; // 4
        case 0x17: return 0x22; // 5
        case 0x16: return 0x23; // 6
        case 0x1A: return 0x24; // 7
        case 0x1C: return 0x25; // 8
        case 0x19: return 0x26; // 9
        case 0x1D: return 0x27; // 0
        case 0x24: return 0x28; // Return
        case 0x35: return 0x29; // Escape
        case 0x33: return 0x2A; // Backspace
        case 0x30: return 0x2B; // Tab
        case 0x31: return 0x2C; // Space
        case 0x1B: return 0x2D; // Minus
        case 0x18: return 0x2E; // Equal
        case 0x21: return 0x2F; // BracketLeft
        case 0x1E: return 0x30; // BracketRight
        case 0x2A: return 0x31; // Backslash
        case 0x29: return 0x33; // Semicolon
        case 0x27: return 0x34; // Quote
        case 0x32: return 0x35; // Grave
        case 0x2B: return 0x36; // Comma
        case 0x2F: return 0x37; // Period
        case 0x2C: return 0x38; // Slash
        case 0x39: return 0x39; // CapsLock
        case 0x7A: return 0x3A; // F1
        case 0x78: return 0x3B; // F2
        case 0x63: return 0x3C; // F3
        case 0x76: return 0x3D; // F4
        case 0x60: return 0x3E; // F5
        case 0x61: return 0x3F; // F6
        case 0x62: return 0x40; // F7
        case 0x64: return 0x41; // F8
        case 0x65: return 0x42; // F9
        case 0x6D: return 0x43; // F10
        case 0x67: return 0x44; // F11
        case 0x6F: return 0x45; // F12
        case 0x73: return 0x4A; // Home
        case 0x74: return 0x4B; // PageUp
        case 0x75: return 0x4C; // ForwardDelete
        case 0x77: return 0x4D; // End
        case 0x79: return 0x4E; // PageDown
        case 0x7C: return 0x4F; // RightArrow
        case 0x7B: return 0x50; // LeftArrow
        case 0x7D: return 0x51; // DownArrow
        case 0x7E: return 0x52; // UpArrow
        case 0x3B: return 0xE0; // ControlLeft
        case 0x38: return 0xE1; // ShiftLeft
        case 0x3A: return 0xE2; // OptionLeft
        case 0x37: return 0xE3; // CommandLeft
        case 0x3E: return 0xE4; // ControlRight
        case 0x3C: return 0xE5; // ShiftRight
        case 0x3D: return 0xE6; // OptionRight
        case 0x36: return 0xE7; // CommandRight
        default: return 0;
    }
}

static uint8_t mac_mods_to_wire(NSEventModifierFlags f) {
    uint8_t m = 0;
    if (f & NSEventModifierFlagShift) m |= 1;
    if (f & NSEventModifierFlagControl) m |= 2;
    if (f & NSEventModifierFlagOption) m |= 4;
    if (f & NSEventModifierFlagCommand) m |= 8;
    return m;
}

@interface VdMetalView : NSView
@property (nonatomic, copy) void (^onResize)(CGSize points, CGFloat scale);
@end

@implementation VdMetalView
- (BOOL)wantsUpdateLayer { return YES; }
- (CALayer *)makeBackingLayer { return [CAMetalLayer layer]; }
- (NSView *)hitTest:(NSPoint)point { (void)point; return nil; }
- (void)layout {
    [super layout];
    CGFloat scale = self.window ? self.window.backingScaleFactor : 2.0;
    if (scale <= 0.0) scale = 2.0;
    self.layer.contentsScale = scale;
    if (self.onResize) {
        self.onResize(self.bounds.size, scale);
    }
}
@end

static NSView *vd_find_webview(NSView *root, int depth) {
    if (!root || depth > 4) return nil;
    Class wkClass = NSClassFromString(@"WKWebView");
    if (wkClass && [root isKindOfClass:wkClass]) {
        return root;
    }
    for (NSView *sub in root.subviews) {
        NSView *found = vd_find_webview(sub, depth + 1);
        if (found) return found;
    }
    return nil;
}

@interface VdMetalRenderer : NSObject
@property (nonatomic, weak) NSWindow *window;
@property (nonatomic, weak) NSView *contentView;
@property (nonatomic, weak) NSView *webView;
@property (nonatomic, strong) VdMetalView *metalView;
@property (nonatomic, strong) CAMetalLayer *metalLayer;
@property (nonatomic, strong) id<MTLDevice> device;
@property (nonatomic, strong) id<MTLCommandQueue> cmdQueue;
@property (nonatomic, strong) id<MTLRenderPipelineState> pipeline;
@property (nonatomic, assign) CVMetalTextureCacheRef texCache;
@property (nonatomic, strong) id<MTLTexture> fallbackTexY;
@property (nonatomic, strong) id<MTLTexture> fallbackTexUV;
@property (nonatomic, assign) uint16_t fallbackW;
@property (nonatomic, assign) uint16_t fallbackH;
@property (nonatomic, assign) uint32_t fallbackFmt;
@property (nonatomic, assign) CGSize viewSizePts;
@property (nonatomic, assign) CGFloat viewScale;
@property (nonatomic, assign) uint16_t lastVideoW;
@property (nonatomic, assign) uint16_t lastVideoH;
@property (nonatomic, assign) uint32_t presentCount;
@property (nonatomic, assign) float casSharpness;
@property (nonatomic, assign) BOOL active;
@property (nonatomic, assign) CGRect hudRectTopLeft;
@property (nonatomic, assign) BOOL hudVisible;
@property (nonatomic, assign) VdMacInputCallback inputCb;
@property (nonatomic, assign) void *inputCtx;
@property (nonatomic, strong) id eventMonitor;
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, NSCursor *> *cursorCache;
@property (nonatomic, strong) NSCursor *activeCursor;
@property (nonatomic, assign) BOOL cursorHidden;
@property (nonatomic, assign) NSEventModifierFlags lastModFlags;
@end

@implementation VdMetalRenderer {
    pthread_mutex_t _mu;
}

- (instancetype)initWithNsView:(NSView *)hostView {
    self = [super init];
    if (!self) return nil;
    pthread_mutex_init(&_mu, NULL);
    _casSharpness = 0.45f;
    _cursorCache = [NSMutableDictionary dictionaryWithCapacity:32];
    _viewScale = 2.0;

    id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
    if (!dev) {
        pthread_mutex_destroy(&_mu);
        return nil;
    }
    _device = dev;
    _cmdQueue = [dev newCommandQueue];
    if (!_cmdQueue) {
        pthread_mutex_destroy(&_mu);
        return nil;
    }

    NSError *err = nil;
    id<MTLLibrary> lib = [dev newLibraryWithSource:kVdMetalShaderSource options:nil error:&err];
    if (!lib) {
        NSLog(@"[VeloDesk Metal] shader compile failed: %@", err);
        pthread_mutex_destroy(&_mu);
        return nil;
    }
    id<MTLFunction> vs = [lib newFunctionWithName:@"vd_fullscreen_vs"];
    id<MTLFunction> fs = [lib newFunctionWithName:@"vd_video_cas_fs"];
    MTLRenderPipelineDescriptor *pdesc = [[MTLRenderPipelineDescriptor alloc] init];
    pdesc.vertexFunction = vs;
    pdesc.fragmentFunction = fs;
    pdesc.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
    _pipeline = [dev newRenderPipelineStateWithDescriptor:pdesc error:&err];
    if (!_pipeline) {
        NSLog(@"[VeloDesk Metal] pipeline create failed: %@", err);
        pthread_mutex_destroy(&_mu);
        return nil;
    }

    CVReturn cvr = CVMetalTextureCacheCreate(kCFAllocatorDefault, NULL, dev, NULL, &_texCache);
    if (cvr != kCVReturnSuccess || !_texCache) {
        pthread_mutex_destroy(&_mu);
        return nil;
    }

    if (hostView) {
        __weak VdMetalRenderer *weakSelf = self;
        vd_run_on_main_sync(^{
            NSWindow *win = hostView.window;
            NSView *content = win ? win.contentView : hostView;
            NSView *wv = vd_find_webview(content, 0);
            self.window = win;
            self.contentView = content;
            self.webView = wv;

            content.wantsLayer = YES;
            VdMetalView *mv = [[VdMetalView alloc] initWithFrame:content.bounds];
            mv.wantsLayer = YES;
            mv.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
            mv.hidden = YES;

            CAMetalLayer *ml = (CAMetalLayer *)mv.layer;
            ml.device = dev;
            ml.pixelFormat = MTLPixelFormatBGRA8Unorm;
            ml.framebufferOnly = YES;
            ml.maximumDrawableCount = 3;
            ml.presentsWithTransaction = NO;
            if ([ml respondsToSelector:@selector(setDisplaySyncEnabled:)]) {
                ml.displaySyncEnabled = NO; // Lowest present latency on macOS WindowServer (0 tearing).
            }
            CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
            if (cs) {
                ml.colorspace = cs;
                CGColorSpaceRelease(cs);
            }
            CGFloat scale = (win && win.backingScaleFactor > 0.0) ? win.backingScaleFactor : 2.0;
            ml.contentsScale = scale;
            ml.drawableSize = CGSizeMake(
                MAX(1.0, content.bounds.size.width * scale),
                MAX(1.0, content.bounds.size.height * scale)
            );
            self.viewSizePts = content.bounds.size;
            self.viewScale = scale;
            self.metalView = mv;
            self.metalLayer = ml;

            mv.onResize = ^(CGSize pts, CGFloat sc) {
                VdMetalRenderer *s = weakSelf;
                if (!s) return;
                pthread_mutex_lock(&s->_mu);
                s.viewSizePts = pts;
                s.viewScale = sc;
                pthread_mutex_unlock(&s->_mu);
            };

            if (wv && wv.superview == content) {
                [content addSubview:mv positioned:NSWindowBelow relativeTo:wv];
            } else {
                [content addSubview:mv positioned:NSWindowBelow relativeTo:nil];
            }
        });
    }

    return self;
}

- (void)computeContentRectForVideoW:(float)vw videoH:(float)vh viewW:(float)ww viewH:(float)wh outRect:(float[4])r {
    if (vw <= 0 || vh <= 0 || ww <= 0 || wh <= 0) {
        r[0] = 0.0f; r[1] = 0.0f; r[2] = 1.0f; r[3] = 1.0f;
        return;
    }
    float va = vw / vh;
    float wa = ww / wh;
    if (va > wa) {
        float scaleY = wa / va;
        r[0] = 0.0f;
        r[1] = (1.0f - scaleY) * 0.5f;
        r[2] = 1.0f;
        r[3] = scaleY;
    } else {
        float scaleX = va / wa;
        r[0] = (1.0f - scaleX) * 0.5f;
        r[1] = 0.0f;
        r[2] = scaleX;
        r[3] = 1.0f;
    }
}

- (void)installInputMonitor {
    if (self.eventMonitor) return;
    __weak VdMetalRenderer *weakSelf = self;
    NSEventMask mask = NSEventMaskMouseMoved |
                       NSEventMaskLeftMouseDragged |
                       NSEventMaskRightMouseDragged |
                       NSEventMaskOtherMouseDragged |
                       NSEventMaskLeftMouseDown |
                       NSEventMaskLeftMouseUp |
                       NSEventMaskRightMouseDown |
                       NSEventMaskRightMouseUp |
                       NSEventMaskOtherMouseDown |
                       NSEventMaskOtherMouseUp |
                       NSEventMaskScrollWheel |
                       NSEventMaskKeyDown |
                       NSEventMaskKeyUp |
                       NSEventMaskFlagsChanged;

    self.eventMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:mask handler:^NSEvent *(NSEvent *ev) {
        VdMetalRenderer *s = weakSelf;
        if (!s || !s.active || !s.window || ev.window != s.window) {
            return ev;
        }

        pthread_mutex_lock(&s->_mu);
        VdMacInputCallback cb = s.inputCb;
        void *ctx = s.inputCtx;
        CGSize pts = s.viewSizePts;
        uint16_t vw = s.lastVideoW;
        uint16_t vh = s.lastVideoH;
        CGRect hud = s.hudRectTopLeft;
        BOOL hudVis = s.hudVisible;
        pthread_mutex_unlock(&s->_mu);

        if (!cb) return ev;

        NSEventType type = ev.type;
        if (type == NSEventTypeKeyDown || type == NSEventTypeKeyUp) {
            uint32_t hid = mac_keycode_to_hid(ev.keyCode);
            if (hid != 0) {
                uint8_t mods = mac_mods_to_wire(ev.modifierFlags);
                uint32_t pressed = (type == NSEventTypeKeyDown) ? 1u : 0u;
                cb(VD_INPUT_KEY, hid, pressed, 0, mods, ctx);
                return nil; // Consumed natively: 0 WKWebView overhead & 0 Cmd-keyup bug!
            }
            return ev;
        }
        if (type == NSEventTypeFlagsChanged) {
            uint32_t hid = mac_keycode_to_hid(ev.keyCode);
            if (hid != 0) {
                NSEventModifierFlags cur = ev.modifierFlags;
                NSEventModifierFlags diff = cur ^ s.lastModFlags;
                s.lastModFlags = cur;
                uint32_t pressed = (cur & diff) != 0 ? 1u : 0u;
                uint8_t mods = mac_mods_to_wire(cur);
                cb(VD_INPUT_KEY, hid, pressed, 0, mods, ctx);
                return nil;
            }
            return ev;
        }

        // Convert AppKit bottom-left window point to top-left logical coordinates.
        NSPoint loc = ev.locationInWindow;
        float topY = (float)(pts.height - loc.y);
        float leftX = (float)loc.x;

        // If cursor is over the floating HUD bar, let WKWebView handle hover/click seamlessly!
        BOOL overHud = hudVis &&
                       leftX >= hud.origin.x &&
                       leftX <= (hud.origin.x + hud.size.width) &&
                       topY >= hud.origin.y &&
                       topY <= (hud.origin.y + hud.size.height);
        if (overHud) {
            [[NSCursor arrowCursor] set];
            return ev;
        }

        if (type == NSEventTypeMouseMoved ||
            type == NSEventTypeLeftMouseDragged ||
            type == NSEventTypeRightMouseDragged ||
            type == NSEventTypeOtherMouseDragged) {
            float rect[4];
            [s computeContentRectForVideoW:(float)vw videoH:(float)vh viewW:(float)pts.width viewH:(float)pts.height outRect:rect];
            float vx = rect[0] * (float)pts.width;
            float vy = rect[1] * (float)pts.height;
            float vrw = fmaxf(1.0f, rect[2] * (float)pts.width);
            float vrh = fmaxf(1.0f, rect[3] * (float)pts.height);
            float nx = fminf(1.0f, fmaxf(0.0f, (leftX - vx) / vrw));
            float ny = fminf(1.0f, fmaxf(0.0f, (topY - vy) / vrh));
            uint32_t xNorm = (uint32_t)lroundf(nx * 65535.0f);
            uint32_t yNorm = (uint32_t)lroundf(ny * 65535.0f);
            cb(VD_INPUT_MOUSE_ABS, xNorm, yNorm, 0, 0, ctx);

            if (s.activeCursor && !s.cursorHidden) {
                [s.activeCursor set];
            }
            // Pass top-edge moves through to WKWebView so the auto-hiding HUD wakes cleanly.
            return (topY <= 44.0f) ? ev : nil;
        }

        if (type == NSEventTypeLeftMouseDown || type == NSEventTypeLeftMouseUp ||
            type == NSEventTypeRightMouseDown || type == NSEventTypeRightMouseUp ||
            type == NSEventTypeOtherMouseDown || type == NSEventTypeOtherMouseUp) {
            uint32_t btn = 1;
            if (type == NSEventTypeRightMouseDown || type == NSEventTypeRightMouseUp) btn = 3;
            else if (type == NSEventTypeOtherMouseDown || type == NSEventTypeOtherMouseUp) btn = 2;
            uint32_t pressed = (type == NSEventTypeLeftMouseDown ||
                                type == NSEventTypeRightMouseDown ||
                                type == NSEventTypeOtherMouseDown) ? 1u : 0u;
            cb(VD_INPUT_MOUSE_BTN, btn, pressed, 0, 0, ctx);
            return nil;
        }

        if (type == NSEventTypeScrollWheel) {
            BOOL smooth = ev.hasPreciseScrollingDeltas;
            int32_t dx = (int32_t)lround(ev.scrollingDeltaX);
            int32_t dy = (int32_t)lround(ev.scrollingDeltaY);
            if (!smooth) {
                dx *= 24;
                dy *= 24;
            }
            cb(VD_INPUT_MOUSE_WHEEL, (uint32_t)dx, (uint32_t)dy, smooth ? 1 : 0, 0, ctx);
            return nil;
        }

        return ev;
    }];
}

- (void)removeInputMonitor {
    if (self.eventMonitor) {
        [NSEvent removeMonitor:self.eventMonitor];
        self.eventMonitor = nil;
    }
}

- (void)setActiveState:(BOOL)active {
    vd_run_on_main_sync(^{
        self.active = active;
        if (self.webView) {
            [self.webView setValue:@(!active) forKey:@"drawsBackground"];
        }
        if (self.metalView) {
            self.metalView.hidden = !active;
            if (active && self.contentView) {
                self.metalView.frame = self.contentView.bounds;
                CGFloat sc = (self.window && self.window.backingScaleFactor > 0.0) ? self.window.backingScaleFactor : 2.0;
                pthread_mutex_lock(&self->_mu);
                self.viewSizePts = self.contentView.bounds.size;
                self.viewScale = sc;
                pthread_mutex_unlock(&self->_mu);
                self.metalLayer.contentsScale = sc;
            }
        }
        if (active) {
            if (self.window) {
                self.window.backgroundColor = [NSColor blackColor];
            }
            [self installInputMonitor];
        } else {
            [self removeInputMonitor];
            [self resetHardwareCursorOnMain];
        }
    });
}

- (void)resetHardwareCursorOnMain {
    if (self.cursorHidden) {
        [NSCursor unhide];
        self.cursorHidden = NO;
    }
    self.activeCursor = nil;
    [[NSCursor arrowCursor] set];
}

- (void)applyCursorShapeId:(uint64_t)shapeId
                   visible:(BOOL)visible
                     width:(uint16_t)w
                    height:(uint16_t)h
                  hotspotX:(uint16_t)hx
                  hotspotY:(uint16_t)hy
                  rgbaData:(const uint8_t *)rgba
                   rgbaLen:(size_t)rgbaLen {
    NSData *copyData = (rgba && rgbaLen > 0) ? [NSData dataWithBytes:rgba length:rgbaLen] : nil;
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!self.active) return;
        if (!visible) {
            if (!self.cursorHidden) {
                [NSCursor hide];
                self.cursorHidden = YES;
            }
            return;
        }
        if (self.cursorHidden) {
            [NSCursor unhide];
            self.cursorHidden = NO;
        }

        NSNumber *key = @(shapeId);
        NSCursor *cursor = self.cursorCache[key];
        if (!cursor && copyData && w > 0 && h > 0 && copyData.length >= (size_t)w * (size_t)h * 4) {
            NSBitmapImageRep *rep = [[NSBitmapImageRep alloc]
                initWithBitmapDataPlanes:NULL
                              pixelsWide:w
                              pixelsHigh:h
                           bitsPerSample:8
                         samplesPerPixel:4
                                hasAlpha:YES
                                isPlanar:NO
                          colorSpaceName:NSCalibratedRGBColorSpace
                            bitmapFormat:NSBitmapFormatAlphaNonpremultiplied
                             bytesPerRow:w * 4
                            bitsPerPixel:32];
            if (rep) {
                memcpy(rep.bitmapData, copyData.bytes, (size_t)w * (size_t)h * 4);
                NSImage *img = [[NSImage alloc] initWithSize:NSMakeSize(w, h)];
                [img addRepresentation:rep];
                cursor = [[NSCursor alloc] initWithImage:img hotSpot:NSMakePoint(hx, hy)];
                if (self.cursorCache.count >= 48) {
                    [self.cursorCache removeAllObjects];
                }
                self.cursorCache[key] = cursor;
            }
        }
        if (cursor) {
            self.activeCursor = cursor;
            [cursor set];
        }
    });
}

- (BOOL)drawTexturesY:(id<MTLTexture>)texY
                texUV:(id<MTLTexture>)texUV
               videoW:(uint16_t)vw
               videoH:(uint16_t)vh
          pixelFormat:(uint32_t)fmt
             toTarget:(id<MTLTexture>)target
          targetWidth:(float)tw
         targetHeight:(float)th
             drawable:(id<CAMetalDrawable>)drawable
         waitComplete:(BOOL)waitComplete {
    if (!texY || !target) return NO;

    pthread_mutex_lock(&_mu);
    float sharpness = self.casSharpness;
    self.lastVideoW = vw;
    self.lastVideoH = vh;
    pthread_mutex_unlock(&_mu);

    VdUniforms u;
    [self computeContentRectForVideoW:(float)vw videoH:(float)vh viewW:tw viewH:th outRect:u.contentRect];
    u.invVideoSize[0] = 1.0f / fmaxf(1.0f, (float)vw);
    u.invVideoSize[1] = 1.0f / fmaxf(1.0f, (float)vh);
    u.casSharpness = sharpness;
    u.pixelFormat = fmt;
    u.videoSize[0] = fmaxf(1.0f, (float)vw);
    u.videoSize[1] = fmaxf(1.0f, (float)vh);
    u.contentPxSize[0] = u.contentRect[2] * tw;
    u.contentPxSize[1] = u.contentRect[3] * th;

    id<MTLCommandBuffer> cmd = [self.cmdQueue commandBuffer];
    if (!cmd) return NO;

    MTLRenderPassDescriptor *rpd = [MTLRenderPassDescriptor renderPassDescriptor];
    rpd.colorAttachments[0].texture = target;
    rpd.colorAttachments[0].loadAction = MTLLoadActionDontCare;
    rpd.colorAttachments[0].storeAction = MTLStoreActionStore;

    id<MTLRenderCommandEncoder> enc = [cmd renderCommandEncoderWithDescriptor:rpd];
    [enc setRenderPipelineState:self.pipeline];
    [enc setFragmentBytes:&u length:sizeof(u) atIndex:0];
    [enc setFragmentTexture:texY atIndex:0];
    [enc setFragmentTexture:(texUV ? texUV : texY) atIndex:1];
    [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    [enc endEncoding];

    if (drawable) {
        [cmd presentDrawable:drawable];
    }
    [cmd commit];
    if (waitComplete) {
        [cmd waitUntilCompleted];
    }
    return YES;
}

static inline BOOL vd_pb_is_10bit_biplanar(OSType pf) {
    return pf == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
        || pf == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
        || pf == kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange
        || pf == kCVPixelFormatType_422YpCbCr10BiPlanarFullRange;
}

static inline BOOL vd_pb_is_full_range(OSType pf) {
    return pf == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        || pf == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
        || pf == kCVPixelFormatType_422YpCbCr10BiPlanarFullRange;
}

static inline uint32_t vd_shader_format_for_pb(OSType pf, BOOL fullRangeHint) {
    if (pf == kCVPixelFormatType_32BGRA) return 1u;
    BOOL is10bit = vd_pb_is_10bit_biplanar(pf);
    BOOL isFull = fullRangeHint || vd_pb_is_full_range(pf);
    if (is10bit) {
        return isFull ? 4u : 2u;
    }
    return isFull ? 3u : 0u;
}

- (BOOL)presentPixelBuffer:(CVPixelBufferRef)pb width:(uint16_t)vw height:(uint16_t)vh fullRange:(BOOL)fullRangeHint {
    if (!pb || !self.metalLayer || !self.texCache) return NO;
    @autoreleasepool {
        pthread_mutex_lock(&_mu);
        CGSize pts = self.viewSizePts;
        CGFloat sc = self.viewScale;
        pthread_mutex_unlock(&_mu);

        CGFloat pxW = MAX(1.0, floor(pts.width * sc));
        CGFloat pxH = MAX(1.0, floor(pts.height * sc));
        CGSize cur = self.metalLayer.drawableSize;
        if (fabs(cur.width - pxW) > 1.0 || fabs(cur.height - pxH) > 1.0) {
            self.metalLayer.drawableSize = CGSizeMake(pxW, pxH);
        }

        id<CAMetalDrawable> drawable = [self.metalLayer nextDrawable];
        if (!drawable) return NO;

        OSType pf = CVPixelBufferGetPixelFormatType(pb);
        if (pf == kCVPixelFormatType_32BGRA || !CVPixelBufferIsPlanar(pb)) {
            size_t bw = CVPixelBufferGetWidth(pb);
            size_t bh = CVPixelBufferGetHeight(pb);
            if (bw == 0 || bh == 0) return NO;
            CVMetalTextureRef cvRgba = NULL;
            CVReturn r0 = CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault, self.texCache, pb, NULL, MTLPixelFormatBGRA8Unorm, bw, bh, 0, &cvRgba
            );
            if (r0 != kCVReturnSuccess || !cvRgba) {
                if (cvRgba) CFRelease(cvRgba);
                return NO;
            }
            BOOL ok = [self drawTexturesY:CVMetalTextureGetTexture(cvRgba)
                                    texUV:nil
                                   videoW:(vw ? vw : (uint16_t)bw)
                                   videoH:(vh ? vh : (uint16_t)bh)
                              pixelFormat:1
                                 toTarget:drawable.texture
                              targetWidth:(float)drawable.texture.width
                             targetHeight:(float)drawable.texture.height
                                 drawable:drawable
                             waitComplete:NO];
            CFRelease(cvRgba);
            self.presentCount++;
            if ((self.presentCount % 30u) == 0u) {
                CVMetalTextureCacheFlush(self.texCache, 0);
            }
            return ok;
        }

        // Zero-copy IOSurface NV12 (8-bit R8/RG8) or P010/Main42210 (10-bit R16/RG16) via CVMetalTextureCache!
        BOOL is10bit = vd_pb_is_10bit_biplanar(pf);
        uint32_t shaderFmt = vd_shader_format_for_pb(pf, fullRangeHint);
        MTLPixelFormat fmtY = is10bit ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm;
        MTLPixelFormat fmtUV = is10bit ? MTLPixelFormatRG16Unorm : MTLPixelFormatRG8Unorm;
        CVMetalTextureRef cvY = NULL;
        CVMetalTextureRef cvUV = NULL;
        size_t yW = CVPixelBufferGetWidthOfPlane(pb, 0);
        size_t yH = CVPixelBufferGetHeightOfPlane(pb, 0);
        size_t uvW = CVPixelBufferGetWidthOfPlane(pb, 1);
        size_t uvH = CVPixelBufferGetHeightOfPlane(pb, 1);
        if (yW == 0 || yH == 0 || uvW == 0 || uvH == 0) return NO;

        CVReturn r0 = CVMetalTextureCacheCreateTextureFromImage(
            kCFAllocatorDefault, self.texCache, pb, NULL, fmtY, yW, yH, 0, &cvY
        );
        CVReturn r1 = CVMetalTextureCacheCreateTextureFromImage(
            kCFAllocatorDefault, self.texCache, pb, NULL, fmtUV, uvW, uvH, 1, &cvUV
        );
        if (r0 != kCVReturnSuccess || r1 != kCVReturnSuccess || !cvY || !cvUV) {
            if (cvY) CFRelease(cvY);
            if (cvUV) CFRelease(cvUV);
            return NO;
        }

        id<MTLTexture> texY = CVMetalTextureGetTexture(cvY);
        id<MTLTexture> texUV = CVMetalTextureGetTexture(cvUV);
        BOOL ok = [self drawTexturesY:texY
                                texUV:texUV
                               videoW:(vw ? vw : (uint16_t)yW)
                               videoH:(vh ? vh : (uint16_t)yH)
                          pixelFormat:shaderFmt
                             toTarget:drawable.texture
                          targetWidth:(float)drawable.texture.width
                         targetHeight:(float)drawable.texture.height
                             drawable:drawable
                         waitComplete:NO];

        CFRelease(cvY);
        CFRelease(cvUV);
        self.presentCount++;
        if ((self.presentCount % 30u) == 0u) {
            CVMetalTextureCacheFlush(self.texCache, 0);
        }
        return ok;
    }
}

- (BOOL)presentCpuPixels:(const uint8_t *)pixels
                     len:(size_t)len
                   width:(uint16_t)vw
                  height:(uint16_t)vh
                  isNv12:(BOOL)isNv12
               fullRange:(BOOL)fullRange {
    if (!pixels || !self.metalLayer || vw == 0 || vh == 0) return NO;
    @autoreleasepool {
        uint32_t fmt = isNv12 ? (fullRange ? 3u : 0u) : 1u;
        if (self.fallbackW != vw || self.fallbackH != vh || self.fallbackFmt != fmt || !self.fallbackTexY) {
            MTLTextureDescriptor *dY = [MTLTextureDescriptor
                texture2DDescriptorWithPixelFormat:(isNv12 ? MTLPixelFormatR8Unorm : MTLPixelFormatBGRA8Unorm)
                                             width:vw
                                            height:vh
                                         mipmapped:NO];
            dY.usage = MTLTextureUsageShaderRead;
            self.fallbackTexY = [self.device newTextureWithDescriptor:dY];
            if (isNv12) {
                MTLTextureDescriptor *dUV = [MTLTextureDescriptor
                    texture2DDescriptorWithPixelFormat:MTLPixelFormatRG8Unorm
                                                 width:MAX(1, vw / 2)
                                                height:MAX(1, vh / 2)
                                             mipmapped:NO];
                dUV.usage = MTLTextureUsageShaderRead;
                self.fallbackTexUV = [self.device newTextureWithDescriptor:dUV];
            } else {
                self.fallbackTexUV = nil;
            }
            self.fallbackW = vw;
            self.fallbackH = vh;
            self.fallbackFmt = fmt;
        }

        if (isNv12) {
            size_t ySize = (size_t)vw * (size_t)vh;
            size_t uvW = vw / 2;
            size_t uvH = vh / 2;
            if (len < ySize + uvW * uvH * 2) return NO;
            [self.fallbackTexY replaceRegion:MTLRegionMake2D(0, 0, vw, vh)
                                 mipmapLevel:0
                                   withBytes:pixels
                                 bytesPerRow:vw];
            [self.fallbackTexUV replaceRegion:MTLRegionMake2D(0, 0, uvW, uvH)
                                  mipmapLevel:0
                                    withBytes:(pixels + ySize)
                                  bytesPerRow:(uvW * 2)];
        } else {
            if (len < (size_t)vw * (size_t)vh * 4) return NO;
            [self.fallbackTexY replaceRegion:MTLRegionMake2D(0, 0, vw, vh)
                                 mipmapLevel:0
                                   withBytes:pixels
                                 bytesPerRow:(vw * 4)];
        }

        pthread_mutex_lock(&_mu);
        CGSize pts = self.viewSizePts;
        CGFloat sc = self.viewScale;
        pthread_mutex_unlock(&_mu);
        CGFloat pxW = MAX(1.0, floor(pts.width * sc));
        CGFloat pxH = MAX(1.0, floor(pts.height * sc));
        self.metalLayer.drawableSize = CGSizeMake(pxW, pxH);

        id<CAMetalDrawable> drawable = [self.metalLayer nextDrawable];
        if (!drawable) return NO;

        return [self drawTexturesY:self.fallbackTexY
                             texUV:self.fallbackTexUV
                            videoW:vw
                            videoH:vh
                       pixelFormat:fmt
                          toTarget:drawable.texture
                       targetWidth:(float)drawable.texture.width
                      targetHeight:(float)drawable.texture.height
                          drawable:drawable
                      waitComplete:NO];
    }
}

- (void)setCasSharpnessLocked:(float)sharpness {
    pthread_mutex_lock(&_mu);
    self.casSharpness = sharpness;
    pthread_mutex_unlock(&_mu);
}

- (void)setVsyncSmooth:(BOOL)smooth {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (self.metalLayer && [self.metalLayer respondsToSelector:@selector(setDisplaySyncEnabled:)]) {
            self.metalLayer.displaySyncEnabled = smooth;
        }
    });
}

- (void)setHudRectLocked:(CGRect)rect visible:(BOOL)visible {
    pthread_mutex_lock(&_mu);
    self.hudRectTopLeft = rect;
    self.hudVisible = visible;
    pthread_mutex_unlock(&_mu);
}

- (void)setInputCallbackLocked:(VdMacInputCallback)cb ctx:(void *)ctx {
    pthread_mutex_lock(&_mu);
    self.inputCb = cb;
    self.inputCtx = ctx;
    pthread_mutex_unlock(&_mu);
}

- (void)shutdown {
    if (self.metalView || self.webView || self.eventMonitor) {
        [self setActiveState:NO];
        vd_run_on_main_sync(^{
            if (self.metalView) {
                [self.metalView removeFromSuperview];
                self.metalView = nil;
            }
        });
    } else {
        self.active = NO;
    }
    if (_texCache) {
        CFRelease(_texCache);
        _texCache = NULL;
    }
    pthread_mutex_destroy(&_mu);
}

@end

// ============================================================================
// C FFI Exports for Rust
// ============================================================================

void *vd_metal_renderer_create(void *ns_view) {
    NSView *view = (__bridge NSView *)ns_view;
    VdMetalRenderer *r = [[VdMetalRenderer alloc] initWithNsView:view];
    if (!r) return NULL;
    return (__bridge_retained void *)r;
}

void vd_metal_renderer_set_active(void *raw, bool active) {
    if (!raw) return;
    VdMetalRenderer *r = (__bridge VdMetalRenderer *)raw;
    [r setActiveState:active ? YES : NO];
}

void vd_metal_renderer_set_cas(void *raw, float sharpness) {
    if (!raw) return;
    VdMetalRenderer *r = (__bridge VdMetalRenderer *)raw;
    [r setCasSharpnessLocked:sharpness];
}

void vd_metal_renderer_set_vsync(void *raw, bool smooth) {
    if (!raw) return;
    VdMetalRenderer *r = (__bridge VdMetalRenderer *)raw;
    [r setVsyncSmooth:smooth ? YES : NO];
}

void vd_metal_renderer_set_hud_rect(void *raw, float x, float y, float w, float h, bool visible) {
    if (!raw) return;
    VdMetalRenderer *r = (__bridge VdMetalRenderer *)raw;
    [r setHudRectLocked:CGRectMake(x, y, w, h) visible:visible ? YES : NO];
}

void vd_metal_renderer_set_input_cb(void *raw, VdMacInputCallback cb, void *ctx) {
    if (!raw) return;
    VdMetalRenderer *r = (__bridge VdMetalRenderer *)raw;
    [r setInputCallbackLocked:cb ctx:ctx];
}

bool vd_metal_renderer_present_pixelbuffer(
    void *raw,
    void *raw_pb,
    uint16_t w,
    uint16_t h,
    bool full_range
) {
    if (!raw || !raw_pb) return false;
    VdMetalRenderer *r = (__bridge VdMetalRenderer *)raw;
    return [r presentPixelBuffer:(CVPixelBufferRef)raw_pb width:w height:h fullRange:full_range ? YES : NO] ? true : false;
}

bool vd_metal_renderer_present_cpu(
    void *raw,
    const uint8_t *pixels,
    size_t len,
    uint16_t w,
    uint16_t h,
    bool is_nv12,
    bool full_range
) {
    if (!raw || !pixels) return false;
    VdMetalRenderer *r = (__bridge VdMetalRenderer *)raw;
    return [r presentCpuPixels:pixels
                           len:len
                         width:w
                        height:h
                        isNv12:is_nv12 ? YES : NO
                     fullRange:full_range ? YES : NO] ? true : false;
}

void vd_metal_renderer_apply_cursor(
    void *raw,
    uint64_t shape_id,
    bool visible,
    uint16_t w,
    uint16_t h,
    uint16_t hx,
    uint16_t hy,
    const uint8_t *rgba,
    size_t rgba_len
) {
    if (!raw) return;
    VdMetalRenderer *r = (__bridge VdMetalRenderer *)raw;
    [r applyCursorShapeId:shape_id
                  visible:visible ? YES : NO
                    width:w
                   height:h
                 hotspotX:hx
                 hotspotY:hy
                 rgbaData:rgba
                  rgbaLen:rgba_len];
}

void vd_metal_renderer_reset_cursor(void *raw) {
    if (!raw) return;
    VdMetalRenderer *r = (__bridge VdMetalRenderer *)raw;
    dispatch_async(dispatch_get_main_queue(), ^{
        [r resetHardwareCursorOnMain];
    });
}

void vd_metal_renderer_destroy(void *raw) {
    if (!raw) return;
    VdMetalRenderer *r = (__bridge_transfer VdMetalRenderer *)raw;
    [r shutdown];
}

/// Real Apple Silicon GPU headless benchmark helper: binds an IOSurface NV12 CVPixelBuffer via
/// CVMetalTextureCache, executes our full 4K BT.709 + AMD FidelityFX CAS Metal render pass into an
/// offscreen 4K BGRA8 render target, waits for GPU completion, and returns total GPU elapsed microseconds.
bool vd_metal_benchmark_offscreen_scaled(
    void *raw_pb,
    uint16_t dst_w,
    uint16_t dst_h,
    uint32_t iterations,
    double *out_avg_ms
) {
    if (!raw_pb || iterations == 0 || !out_avg_ms) return false;
    @autoreleasepool {
        VdMetalRenderer *r = [[VdMetalRenderer alloc] initWithNsView:nil];
        if (!r || !r.texCache) return false;

        CVPixelBufferRef pb = (CVPixelBufferRef)raw_pb;
        OSType pf = CVPixelBufferGetPixelFormatType(pb);
        BOOL is10bit = vd_pb_is_10bit_biplanar(pf);
        uint32_t shaderFmt = vd_shader_format_for_pb(pf, NO);
        MTLPixelFormat fmtY = is10bit ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm;
        MTLPixelFormat fmtUV = is10bit ? MTLPixelFormatRG16Unorm : MTLPixelFormatRG8Unorm;
        size_t yW = CVPixelBufferGetWidthOfPlane(pb, 0);
        size_t yH = CVPixelBufferGetHeightOfPlane(pb, 0);
        size_t uvW = CVPixelBufferGetWidthOfPlane(pb, 1);
        size_t uvH = CVPixelBufferGetHeightOfPlane(pb, 1);
        if (yW == 0 || yH == 0) {
            [r shutdown];
            return false;
        }
        size_t rtW = dst_w > 0 ? (size_t)dst_w : yW;
        size_t rtH = dst_h > 0 ? (size_t)dst_h : yH;

        MTLTextureDescriptor *td = [MTLTextureDescriptor
            texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                         width:rtW
                                        height:rtH
                                     mipmapped:NO];
        td.usage = MTLTextureUsageRenderTarget;
        td.storageMode = MTLStorageModePrivate;
        id<MTLTexture> rt = [r.device newTextureWithDescriptor:td];
        if (!rt) {
            [r shutdown];
            return false;
        }

        // Warm-up 2 passes
        for (int i = 0; i < 2; i++) {
            CVMetalTextureRef cvY = NULL, cvUV = NULL;
            CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, r.texCache, pb, NULL, fmtY, yW, yH, 0, &cvY);
            CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, r.texCache, pb, NULL, fmtUV, uvW, uvH, 1, &cvUV);
            [r drawTexturesY:CVMetalTextureGetTexture(cvY)
                       texUV:CVMetalTextureGetTexture(cvUV)
                      videoW:(uint16_t)yW
                      videoH:(uint16_t)yH
                 pixelFormat:shaderFmt
                    toTarget:rt
                 targetWidth:(float)rtW
                targetHeight:(float)rtH
                    drawable:nil
                waitComplete:YES];
            if (cvY) CFRelease(cvY);
            if (cvUV) CFRelease(cvUV);
        }

        CFAbsoluteTime t0 = CFAbsoluteTimeGetCurrent();
        for (uint32_t i = 0; i < iterations; i++) {
            CVMetalTextureRef cvY = NULL, cvUV = NULL;
            CVReturn r0 = CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, r.texCache, pb, NULL, fmtY, yW, yH, 0, &cvY);
            CVReturn r1 = CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, r.texCache, pb, NULL, fmtUV, uvW, uvH, 1, &cvUV);
            if (r0 != kCVReturnSuccess || r1 != kCVReturnSuccess) {
                if (cvY) CFRelease(cvY);
                if (cvUV) CFRelease(cvUV);
                [r shutdown];
                return false;
            }
            [r drawTexturesY:CVMetalTextureGetTexture(cvY)
                       texUV:CVMetalTextureGetTexture(cvUV)
                      videoW:(uint16_t)yW
                      videoH:(uint16_t)yH
                 pixelFormat:shaderFmt
                    toTarget:rt
                 targetWidth:(float)rtW
                targetHeight:(float)rtH
                    drawable:nil
                waitComplete:YES];
            CFRelease(cvY);
            CFRelease(cvUV);
            if ((i % 30u) == 29u) {
                CVMetalTextureCacheFlush(r.texCache, 0);
            }
        }
        double elapsed_ms = (CFAbsoluteTimeGetCurrent() - t0) * 1000.0;
        *out_avg_ms = elapsed_ms / (double)iterations;
        [r shutdown];
        return true;
    }
}

bool vd_metal_benchmark_offscreen_4k(void *raw_pb, uint32_t iterations, double *out_avg_ms) {
    return vd_metal_benchmark_offscreen_scaled(raw_pb, 0, 0, iterations, out_avg_ms);
}

/// Renders one frame offscreen into a shared BGRA8 texture and reads back the center pixel as RGBA.
bool vd_metal_test_render_sample_rgba(void *raw_pb, bool full_range, uint8_t *out_rgba) {
    if (!raw_pb || !out_rgba) return false;
    @autoreleasepool {
        VdMetalRenderer *r = [[VdMetalRenderer alloc] initWithNsView:nil];
        if (!r || !r.texCache) return false;
        [r setCasSharpnessLocked:0.0f];

        CVPixelBufferRef pb = (CVPixelBufferRef)raw_pb;
        OSType pf = CVPixelBufferGetPixelFormatType(pb);
        BOOL is10bit = vd_pb_is_10bit_biplanar(pf);
        uint32_t shaderFmt = vd_shader_format_for_pb(pf, full_range ? YES : NO);
        MTLPixelFormat fmtY = is10bit ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm;
        MTLPixelFormat fmtUV = is10bit ? MTLPixelFormatRG16Unorm : MTLPixelFormatRG8Unorm;
        size_t yW = CVPixelBufferGetWidthOfPlane(pb, 0);
        size_t yH = CVPixelBufferGetHeightOfPlane(pb, 0);
        size_t uvW = CVPixelBufferGetWidthOfPlane(pb, 1);
        size_t uvH = CVPixelBufferGetHeightOfPlane(pb, 1);
        if (yW == 0 || yH == 0) {
            [r shutdown];
            return false;
        }

        MTLTextureDescriptor *td = [MTLTextureDescriptor
            texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                         width:yW
                                        height:yH
                                     mipmapped:NO];
        td.usage = MTLTextureUsageRenderTarget;
        td.storageMode = MTLStorageModeShared;
        id<MTLTexture> rt = [r.device newTextureWithDescriptor:td];
        if (!rt) {
            [r shutdown];
            return false;
        }

        CVMetalTextureRef cvY = NULL, cvUV = NULL;
        CVReturn r0 = CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, r.texCache, pb, NULL, fmtY, yW, yH, 0, &cvY);
        CVReturn r1 = CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, r.texCache, pb, NULL, fmtUV, uvW, uvH, 1, &cvUV);
        if (r0 != kCVReturnSuccess || r1 != kCVReturnSuccess || !cvY || !cvUV) {
            if (cvY) CFRelease(cvY);
            if (cvUV) CFRelease(cvUV);
            [r shutdown];
            return false;
        }
        BOOL ok = [r drawTexturesY:CVMetalTextureGetTexture(cvY)
                             texUV:CVMetalTextureGetTexture(cvUV)
                            videoW:(uint16_t)yW
                            videoH:(uint16_t)yH
                       pixelFormat:shaderFmt
                          toTarget:rt
                       targetWidth:(float)yW
                      targetHeight:(float)yH
                          drawable:nil
                      waitComplete:YES];
        CFRelease(cvY);
        CFRelease(cvUV);
        if (ok) {
            uint8_t bgra[4] = {0, 0, 0, 255};
            [rt getBytes:bgra bytesPerRow:4 fromRegion:MTLRegionMake2D(yW / 2, yH / 2, 1, 1) mipmapLevel:0];
            out_rgba[0] = bgra[2]; // R
            out_rgba[1] = bgra[1]; // G
            out_rgba[2] = bgra[0]; // B
            out_rgba[3] = bgra[3]; // A
        }
        [r shutdown];
        return ok ? true : false;
    }
}
