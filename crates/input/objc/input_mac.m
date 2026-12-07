#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ApplicationServices/ApplicationServices.h>
#import <AppKit/AppKit.h>

#include <stdint.h>
#include <stdbool.h>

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
    CGEventRef ev = CGEventCreateKeyboardEvent(NULL, (CGKeyCode)mac_keycode, pressed ? true : false);
    if (!ev) return;
    CGEventFlags flags = 0;
    if (modifiers & (1 << 0)) flags |= kCGEventFlagMaskShift;
    if (modifiers & (1 << 1)) flags |= kCGEventFlagMaskControl;
    if (modifiers & (1 << 2)) flags |= kCGEventFlagMaskAlternate;
    if (modifiers & (1 << 3)) flags |= kCGEventFlagMaskCommand;
    CGEventSetFlags(ev, flags);
    CGEventPost(kCGHIDEventTap, ev);
    CFRelease(ev);
}
