#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ApplicationServices/ApplicationServices.h>
#import <AppKit/AppKit.h>

#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

static CGEventSourceRef vd_event_source(void) {
    static CGEventSourceRef src = NULL;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        src = CGEventSourceCreate(kCGEventSourceStatePrivate);
    });
    return src;
}

static bool is_mac_modifier_keycode(uint16_t kc) {
    return kc == 0x36 || kc == 0x37 || kc == 0x38 || kc == 0x39 ||
           kc == 0x3A || kc == 0x3B || kc == 0x3C || kc == 0x3D || kc == 0x3E;
}

bool vd_mac_has_accessibility_permission(void) {
    return AXIsProcessTrusted();
}

bool vd_mac_request_accessibility_permission(void) {
    const void *keys[] = { kAXTrustedCheckOptionPrompt };
    const void *vals[] = { kCFBooleanTrue };
    CFDictionaryRef opts = CFDictionaryCreate(
        kCFAllocatorDefault, keys, vals, 1,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks
    );
    bool trusted = AXIsProcessTrustedWithOptions(opts);
    CFRelease(opts);
    return trusted;
}

static CGPoint current_mouse_point(void) {
    CGEventRef ev = CGEventCreate(NULL);
    CGPoint pt = ev ? CGEventGetLocation(ev) : CGPointZero;
    if (ev) CFRelease(ev);
    return pt;
}

void vd_mac_mouse_move_abs(uint16_t x_norm, uint16_t y_norm) {
    CGRect bounds = CGDisplayBounds(CGMainDisplayID());
    double x = bounds.origin.x + ((double)x_norm / 65535.0) * bounds.size.width;
    double y = bounds.origin.y + ((double)y_norm / 65535.0) * bounds.size.height;
    CGPoint pt = CGPointMake(x, y);
    CGEventRef ev = CGEventCreateMouseEvent(NULL, kCGEventMouseMoved, pt, kCGMouseButtonLeft);
    if (ev) {
        CGEventPost(kCGHIDEventTap, ev);
        CFRelease(ev);
    }
}

void vd_mac_mouse_move_rel(int16_t dx, int16_t dy) {
    CGPoint cur = current_mouse_point();
    CGPoint pt = CGPointMake(cur.x + (double)dx, cur.y + (double)dy);
    CGEventRef ev = CGEventCreateMouseEvent(NULL, kCGEventMouseMoved, pt, kCGMouseButtonLeft);
    if (ev) {
        CGEventPost(kCGHIDEventTap, ev);
        CFRelease(ev);
    }
}

void vd_mac_mouse_button(uint8_t button, bool pressed) {
    CGPoint pt = current_mouse_point();
    CGEventType et = kCGEventLeftMouseDown;
    CGMouseButton mb = kCGMouseButtonLeft;
    if (button == 1) {
        et = pressed ? kCGEventLeftMouseDown : kCGEventLeftMouseUp;
        mb = kCGMouseButtonLeft;
    } else if (button == 2) {
        et = pressed ? kCGEventRightMouseDown : kCGEventRightMouseUp;
        mb = kCGMouseButtonRight;
    } else {
        et = pressed ? kCGEventOtherMouseDown : kCGEventOtherMouseUp;
        mb = kCGMouseButtonCenter;
    }
    CGEventRef ev = CGEventCreateMouseEvent(NULL, et, pt, mb);
    if (ev) {
        CGEventPost(kCGHIDEventTap, ev);
        CFRelease(ev);
    }
}

void vd_mac_mouse_wheel(int16_t dx, int16_t dy, bool smooth) {
    CGScrollEventUnit unit = smooth ? kCGScrollEventUnitPixel : kCGScrollEventUnitLine;
    CGEventRef ev = CGEventCreateScrollWheelEvent(NULL, unit, 2, (int32_t)dy, (int32_t)dx);
    if (ev) {
        CGEventPost(kCGHIDEventTap, ev);
        CFRelease(ev);
    }
}

void vd_mac_key_event(uint16_t mac_keycode, bool pressed, uint8_t modifiers) {
    CGEventSourceRef src = vd_event_source();
    CGEventRef ev = CGEventCreateKeyboardEvent(src, (CGKeyCode)mac_keycode, pressed ? true : false);
    if (!ev) return;

    CGEventFlags flags = 0;
    if (modifiers & (1 << 0)) flags |= kCGEventFlagMaskShift;
    if (modifiers & (1 << 1)) flags |= kCGEventFlagMaskControl;
    if (modifiers & (1 << 2)) flags |= kCGEventFlagMaskAlternate;
    if (modifiers & (1 << 3)) flags |= kCGEventFlagMaskCommand;

    if (is_mac_modifier_keycode(mac_keycode)) {
        // Ensure modifier flag matches the key being pressed/released and emit FlagsChanged!
        CGEventFlags own = 0;
        if (mac_keycode == 0x38 || mac_keycode == 0x3C) own = kCGEventFlagMaskShift;
        else if (mac_keycode == 0x3B || mac_keycode == 0x3E) own = kCGEventFlagMaskControl;
        else if (mac_keycode == 0x3A || mac_keycode == 0x3D) own = kCGEventFlagMaskAlternate;
        else if (mac_keycode == 0x37 || mac_keycode == 0x36) own = kCGEventFlagMaskCommand;
        if (pressed) {
            flags |= own;
        }
        CGEventSetType(ev, kCGEventFlagsChanged);
    }

    CGEventSetFlags(ev, flags);
    CGEventPost(kCGHIDEventTap, ev);
    CFRelease(ev);
}

void vd_mac_release_modifiers(void) {
    const uint16_t mods[4] = { 0x37, 0x3B, 0x38, 0x3A };
    CGEventSourceRef src = vd_event_source();
    for (int i = 0; i < 4; i++) {
        CGEventRef ev = CGEventCreateKeyboardEvent(src, (CGKeyCode)mods[i], false);
        if (ev) {
            CGEventSetType(ev, kCGEventFlagsChanged);
            CGEventSetFlags(ev, 0);
            CGEventPost(kCGHIDEventTap, ev);
            CFRelease(ev);
        }
    }
}

int64_t vd_mac_clipboard_change_count(void) {
    @autoreleasepool {
        return (int64_t)[[NSPasteboard generalPasteboard] changeCount];
    }
}

char *vd_mac_clipboard_get_text(size_t *out_len) {
    if (out_len) *out_len = 0;
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        NSString *str = [pb stringForType:NSPasteboardTypeString];
        if (!str) return NULL;
        NSData *data = [str dataUsingEncoding:NSUTF8StringEncoding];
        if (!data || data.length == 0) return NULL;
        size_t len = (size_t)data.length;
        char *buf = (char *)malloc(len);
        if (!buf) return NULL;
        memcpy(buf, data.bytes, len);
        if (out_len) *out_len = len;
        return buf;
    }
}

void vd_mac_clipboard_free(char *ptr) {
    if (ptr) free(ptr);
}

bool vd_mac_clipboard_set_text(const uint8_t *utf8, size_t len) {
    @autoreleasepool {
        NSString *str = @"";
        if (utf8 && len > 0) {
            str = [[NSString alloc] initWithBytes:utf8 length:len encoding:NSUTF8StringEncoding];
            if (!str) return false;
        }
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        [pb clearContents];
        return [pb setString:str forType:NSPasteboardTypeString] ? true : false;
    }
}
