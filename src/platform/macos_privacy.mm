#import <AppKit/AppKit.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <atomic>

bool SetupEventTapOnMainThread();
void TeardownEventTapOnMainThread();
extern "C" bool MacSetPrivacyMode(bool on);
extern void (*MacPrivacyBlackoutLost)();

@interface OBFPrivacyView : NSView
@property(nonatomic, strong) NSImage *logo;
@property(nonatomic) NSUInteger step;
@end

@implementation OBFPrivacyView
- (BOOL)isOpaque { return YES; }

- (void)drawRect:(NSRect)dirtyRect {
    [NSColor.blackColor setFill];
    NSRectFill(dirtyRect);

    NSString *title = @"OpenBitFun";
    NSString *text = [[NSLocale.preferredLanguages.firstObject lowercaseString] hasPrefix:@"zh"]
        ? @"正在通过远程桌面控制此设备" : @"This device is under remote control.";
    NSDictionary *heading = @{
        NSFontAttributeName: [NSFont systemFontOfSize:24 weight:NSFontWeightSemibold],
        NSForegroundColorAttributeName: [NSColor colorWithWhite:0.94 alpha:1],
    };
    NSDictionary *caption = @{
        NSFontAttributeName: [NSFont systemFontOfSize:16],
        NSForegroundColorAttributeName: [NSColor colorWithWhite:0.71 alpha:1],
    };
    NSSize a = [title sizeWithAttributes:heading], b = [text sizeWithAttributes:caption];
    const CGFloat logoSize = 104, logoGap = 24, captionGap = 12;
    CGFloat w = MAX(logoSize, MAX(a.width, b.width));
    CGFloat h = logoSize + logoGap + a.height + captionGap + b.height;
    CGFloat scale = MIN(1., 0.9 * MIN(NSWidth(self.bounds) / w, NSHeight(self.bounds) / h));
    if (scale <= 0) return;
    CGFloat x = w / 2 + (NSWidth(self.bounds) / scale - w) * (0.08 + 0.84 * fmod(0.5 + _step * 0.382, 1.));
    CGFloat y = (NSHeight(self.bounds) / scale - h) * (0.08 + 0.84 * fmod(0.5 + _step * 0.293, 1.));
    [NSGraphicsContext saveGraphicsState];
    CGContextScaleCTM(NSGraphicsContext.currentContext.CGContext, scale, scale);
    [text drawAtPoint:NSMakePoint(round(x - b.width / 2), round(y)) withAttributes:caption];
    [title drawAtPoint:NSMakePoint(round(x - a.width / 2), round(y + b.height + captionGap)) withAttributes:heading];
    [_logo drawInRect:NSMakeRect(round(x - logoSize / 2), round(y + h - logoSize), logoSize, logoSize)];
    [NSGraphicsContext restoreGraphicsState];
}
@end

// The headless host pumps CFRunLoop rather than NSApplication.run. Repaint
// explicitly on the main queue, including after display topology changes.
@interface OBFPrivacyCurtain : NSObject <NSWindowDelegate>
@property(nonatomic, strong) NSImage *logo;
@property(nonatomic, strong) NSArray<NSPanel *> *panels;
@property(nonatomic, strong) NSTimer *timer;
@property(nonatomic) NSApplicationActivationPolicy originalPolicy;
@property(nonatomic) BOOL cursorHidden;
- (void)refresh;
@end

static OBFPrivacyCurtain *curtain;
static std::atomic<int32_t> activeOwner{0};
static void (*notifyLost)(int32_t);
static void FallBackToBlackout();

static void ScreensChanged(CGDirectDisplayID, CGDisplayChangeSummaryFlags flags, void *) {
    if (!(flags & kCGDisplayBeginConfigurationFlag)) {
        dispatch_async(dispatch_get_main_queue(), ^{
            @autoreleasepool { [curtain refresh]; }
        });
    }
}

@implementation OBFPrivacyCurtain
- (void)close {
    CGDisplayRemoveReconfigurationCallback(ScreensChanged, nullptr);
    [_timer invalidate];
    _timer = nil;
    if (_cursorHidden) {
        if (CGDisplayShowCursor(kCGNullDirectDisplay) != kCGErrorSuccess)
            NSLog(@"Could not restore the local cursor after privacy mode");
        _cursorHidden = NO;
    }
    for (NSPanel *panel in _panels) {
        panel.delegate = nil;
        [panel close];
    }
    _panels = nil;
    [NSApp setActivationPolicy:_originalPolicy];
}

- (void)advance:(NSTimer *)timer {
    @autoreleasepool {
        for (NSPanel *panel in _panels) {
            OBFPrivacyView *view = (OBFPrivacyView *)panel.contentView;
            view.step++;
            [view display];
        }
    }
}

- (BOOL)coverScreens {
    NSArray<NSScreen *> *screens = NSScreen.screens;
    uint32_t count = 0;
    if (!screens.count || CGGetActiveDisplayList(0, nullptr, &count) != kCGErrorSuccess ||
        count != screens.count) return NO;

    NSMutableArray *next = [NSMutableArray array];
    for (NSScreen *screen in screens) {
        CGDirectDisplayID display = [screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue];
        // AppKit can still report the previous layout at hot-plug time.
        CGRect bounds = CGDisplayBounds(display);
        NSRect frame = NSMakeRect(CGRectGetMinX(bounds), NSHeight(screens.firstObject.frame) -
            CGRectGetMaxY(bounds), CGRectGetWidth(bounds), CGRectGetHeight(bounds));
        if (!CGDisplayIsActive(display) || !NSEqualRects(frame, screen.frame)) {
            for (NSPanel *failed in next) [failed close];
            return NO;
        }
        NSPanel *panel = [[NSPanel alloc] initWithContentRect:screen.frame
            styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
            backing:NSBackingStoreBuffered defer:NO];
        panel.releasedWhenClosed = NO;
        // Candidate windows from input methods may sit above the screen saver.
        panel.level = CGWindowLevelForKey(kCGMaximumWindowLevelKey);
        panel.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
            NSWindowCollectionBehaviorStationary | NSWindowCollectionBehaviorIgnoresCycle |
            NSWindowCollectionBehaviorFullScreenAuxiliary;
        panel.ignoresMouseEvents = YES;
        panel.hidesOnDeactivate = NO;
        panel.hasShadow = NO;
        panel.backgroundColor = NSColor.blackColor;
        panel.opaque = YES;
        panel.animationBehavior = NSWindowAnimationBehaviorNone;
        OBFPrivacyView *view = [[OBFPrivacyView alloc] initWithFrame:panel.contentView.bounds];
        view.logo = _logo;
        panel.contentView = view;
        [panel setFrame:screen.frame display:YES];
        [panel orderFrontRegardless];
        [view display];
        if (panel) [next addObject:panel];
        if (!panel.visible || !NSEqualRects(screen.frame, panel.frame)) {
            for (NSPanel *failed in next) [failed close];
            return NO;
        }
    }
    for (NSPanel *old in _panels) {
        old.delegate = nil;
        [old close];
    }
    _panels = next;
    for (NSPanel *panel in _panels) panel.delegate = self;
    return YES;
}

- (BOOL)show {
    _originalPolicy = NSApp.activationPolicy;
    if (!_logo || (_originalPolicy != NSApplicationActivationPolicyAccessory &&
        ![NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory]) ||
        CGDisplayRegisterReconfigurationCallback(ScreensChanged, nullptr) != kCGErrorSuccess ||
        ![self coverScreens]) return NO;
    // CoreGraphics counts cursor hides globally, regardless of the display
    // argument. Balance one successful hide across all monitors and refreshes.
    _cursorHidden = CGDisplayHideCursor(kCGNullDirectDisplay) == kCGErrorSuccess;
    if (!_cursorHidden) NSLog(@"Could not hide the local cursor during privacy mode");
    _timer = [NSTimer scheduledTimerWithTimeInterval:15 target:self selector:@selector(advance:)
                                           userInfo:nil repeats:YES];
    return YES;
}

- (void)windowWillClose:(NSNotification *)notification {
    if (self == curtain) {
        // The closing window must not be closed a second time on fallback.
        NSMutableArray *others = [_panels mutableCopy];
        [others removeObject:notification.object];
        _panels = others;
        FallBackToBlackout();
    }
}

- (void)refresh {
    if (![self coverScreens]) FallBackToBlackout();
}
@end

static void PrivacyLost() {
    MacPrivacyBlackoutLost = nullptr;
    int32_t owner = activeOwner.exchange(0);
    auto lost = notifyLost;
    if (owner && lost) dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
        lost(owner);
    });
}

static bool Blackout() {
    // Keep the opaque panels in place until the original gamma protection
    // has been applied. Only then may the ordinary capturer be used again.
    bool success = MacSetPrivacyMode(true);
    if (success) MacPrivacyBlackoutLost = PrivacyLost;
    [curtain close];
    curtain = nil;
    return success;
}

static void FallBackToBlackout() {
    NSLog(@"OpenBitFun privacy curtain unavailable, switching to display blackout");
    if (!Blackout()) PrivacyLost();
}

extern "C" bool OBFPrivacyActive() {
    return activeOwner.load() != 0;
}

extern "C" bool OBFSetPrivacyOwner(int32_t owner, const uint8_t *logo, size_t length, void (*lost)(int32_t)) {
    if (!owner && !OBFPrivacyActive()) return true;
    if (!NSThread.isMainThread) {
        __block bool result = false;
        dispatch_sync(dispatch_get_main_queue(), ^{
            result = OBFSetPrivacyOwner(owner, logo, length, lost);
        });
        return result;
    }
    @autoreleasepool {
        if (!owner) {
            activeOwner.store(0);
            MacPrivacyBlackoutLost = nullptr;
            if (!curtain) return MacSetPrivacyMode(false);
            [curtain close];
            curtain = nil;
            TeardownEventTapOnMainThread();
            return true;
        }
        if (!SetupEventTapOnMainThread()) return false;
        curtain = [OBFPrivacyCurtain new];
        curtain.logo = [[NSImage alloc] initWithData:[NSData dataWithBytes:logo length:length]];
        if (![curtain show] && !Blackout()) return false;
        notifyLost = lost;
        activeOwner.store(owner);
        return true;
    }
}

// ScreenCaptureKit must explicitly exclude the host process. Window sharing
// flags alone cannot keep the curtain out of the controller's video stream.
@interface OBFPrivacyStream : NSObject <SCStreamOutput, SCStreamDelegate>
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) dispatch_semaphore_t firstFrame;
@property(nonatomic, strong) id pending;
@property(nonatomic) BOOL stopped;
@property(nonatomic) size_t width;
@property(nonatomic) size_t height;
@end

@implementation OBFPrivacyStream
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    NSLog(@"Privacy capture stopped: %@", error.localizedDescription);
    @synchronized (self) {
        _stopped = YES;
        if (_firstFrame) dispatch_semaphore_signal(_firstFrame);
    }
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) return;
    NSArray *info = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    NSNumber *status = info.firstObject[SCStreamFrameInfoStatus];
    CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (!image || !status || status.integerValue != SCFrameStatusComplete) return;
    @synchronized (self) {
        _pending = (__bridge id)image;
        if (_firstFrame) {
            dispatch_semaphore_signal(_firstFrame);
            _firstFrame = nil;
        }
    }
}

- (BOOL)start:(CGDirectDisplayID)displayID {
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block SCShareableContent *content;
    [SCShareableContent getShareableContentWithCompletionHandler:^(SCShareableContent *value, NSError *error) {
        if (error) NSLog(@"Privacy capture unavailable: %@", error.localizedDescription);
        content = value;
        dispatch_semaphore_signal(ready);
    }];
    if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC))) return NO;
    SCDisplay *target = nil;
    SCRunningApplication *host = nil;
    for (SCDisplay *display in content.displays)
        if (display.displayID == displayID) target = display;
    for (SCRunningApplication *app in content.applications)
        if (app.processID == getpid()) host = app;
    if (!host) {
        for (SCWindow *window in content.windows)
            if (window.owningApplication.processID == getpid()) host = window.owningApplication;
    }
    if (!target || !host) return NO;
    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:target
        excludingApplications:@[host] exceptingWindows:@[]];
    SCStreamConfiguration *config = [SCStreamConfiguration new];
    config.width = _width;
    config.height = _height;
    config.showsCursor = NO;
    config.pixelFormat = kCVPixelFormatType_32BGRA;
    config.minimumFrameInterval = CMTimeMake(1, 60);
    _stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    dispatch_queue_t queue = dispatch_queue_create("openbitfun.privacy.screen", DISPATCH_QUEUE_SERIAL);
    if (![_stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:queue error:nil])
        return NO;
    dispatch_semaphore_t frame = _firstFrame = dispatch_semaphore_create(0);
    __weak OBFPrivacyStream *weakSelf = self;
    [_stream startCaptureWithCompletionHandler:^(NSError *error) {
        if (error) [weakSelf stream:weakSelf.stream didStopWithError:error];
    }];
    if (dispatch_semaphore_wait(frame, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC))) return NO;
    @synchronized (self) {
        return !_stopped && _pending != nil;
    }
}

- (void)close {
    [_stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:nil];
    [_stream stopCaptureWithCompletionHandler:nil];
}
@end

extern "C" void *OBFNewPrivacyStream(CGDirectDisplayID display, size_t width, size_t height) {
    @autoreleasepool {
        __block OBFPrivacyCurtain *session;
        dispatch_sync(dispatch_get_main_queue(), ^{ session = curtain; });
        if (!session) return nullptr;
        OBFPrivacyStream *capture = [OBFPrivacyStream new];
        capture.width = width;
        capture.height = height;
        if ([capture start:display]) return (__bridge_retained void *)capture;
        [capture close];
        dispatch_sync(dispatch_get_main_queue(), ^{
            if (session == curtain) FallBackToBlackout();
        });
        return nullptr;
    }
}

static int32_t ReadPrivacyFrame(OBFPrivacyStream *capture, uint8_t *dest, size_t length) {
    __attribute__((objc_precise_lifetime)) id frame;
    @synchronized (capture) {
        if (capture.stopped) return -1;
        frame = capture.pending;
        capture.pending = nil;
    }
    if (!frame) return 0;
    CVPixelBufferRef image = (__bridge CVPixelBufferRef)frame;
    size_t width = CVPixelBufferGetWidth(image), height = CVPixelBufferGetHeight(image);
    size_t stride = CVPixelBufferGetBytesPerRow(image);
    if (width != capture.width || height != capture.height || stride < width * 4 ||
        length != width * height * 4 || CVPixelBufferGetPixelFormatType(image) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess)
        return -1;
    const uint8_t *src = (const uint8_t *)CVPixelBufferGetBaseAddress(image);
    if (src) {
        for (size_t row = 0; row < height; ++row)
            memcpy(dest + row * width * 4, src + row * stride, width * 4);
    }
    CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
    return src ? 1 : -1;
}

extern "C" int32_t OBFReadPrivacyFrame(void *ptr, uint8_t *dest, size_t length) {
    @autoreleasepool {
        return ReadPrivacyFrame((__bridge OBFPrivacyStream *)ptr, dest, length);
    }
}

extern "C" void OBFClosePrivacyStream(void *ptr) {
    @autoreleasepool {
        OBFPrivacyStream *capture = (__bridge_transfer OBFPrivacyStream *)ptr;
        [capture close];
    }
}
