// Native macOS Touch Bar live audio-reactive OLED animation for Handy.
// Uses AppKit's NSTouchBar system-modal presentation so the animation appears
// across the full Touch Bar even while Handy runs in the background as a menu
// bar (Accessory) app, and cleanly dismisses back to the user's normal Touch Bar
// as soon as recording / transcribing / post-processing finishes.

#import <Cocoa/Cocoa.h>
#import <os/lock.h>
#import <dlfcn.h>
#import <math.h>
#import <stdint.h>
#import <string.h>

// Touch Bar state codes shared with Rust (src-tauri/src/touchbar.rs)
enum {
    HANDY_TB_HIDDEN       = 0,
    HANDY_TB_RECORDING    = 1,
    HANDY_TB_TRANSCRIBING = 2,
    HANDY_TB_PROCESSING   = 3,
};

typedef void (*DFRCloseBoxFn)(BOOL);

static NSString * const kHandyTouchBarItemId = @"com.pais.handy.touchbar.visualizer";
static NSString * const kHandySystemTrayId   = @"com.pais.handy.touchbar.modal";

// Lock-protected live FFT spectrum shared between audio thread and 60 FPS UI timer.
static os_unfair_lock gLevelsLock = OS_UNFAIR_LOCK_INIT;
static float gRawLevels[16] = {0};
static size_t gRawLevelCount = 0;

static void HandyDisableCloseBox(void) {
    static dispatch_once_t onceToken;
    static DFRCloseBoxFn fn = NULL;
    dispatch_once(&onceToken, ^{
        void *handle = dlopen(
            "/System/Library/PrivateFrameworks/DFRFoundation.framework/DFRFoundation",
            RTLD_LAZY
        );
        if (handle) {
            fn = (DFRCloseBoxFn)dlsym(handle, "DFRSystemModalShowsCloseBoxWhenFrontMost");
        }
    });
    if (fn) {
        fn(NO);
    }
}

static BOOL HandyPresentModalTouchBar(NSTouchBar *bar) {
    Class tbClass = [NSTouchBar class];
    SEL fullWidthSel = NSSelectorFromString(
        @"presentSystemModalTouchBar:placement:systemTrayItemIdentifier:"
    );
    if ([tbClass respondsToSelector:fullWidthSel]) {
        typedef void (*PresentPlacementFn)(id, SEL, NSTouchBar *, long long, NSTouchBarItemIdentifier);
        PresentPlacementFn fn = (PresentPlacementFn)[tbClass methodForSelector:fullWidthSel];
        // placement = 1 spans the full Touch Bar width (like Siri).
        fn(tbClass, fullWidthSel, bar, 1, kHandySystemTrayId);
        return YES;
    }

    SEL standardSel = NSSelectorFromString(
        @"presentSystemModalTouchBar:systemTrayItemIdentifier:"
    );
    if ([tbClass respondsToSelector:standardSel]) {
        typedef void (*PresentFn)(id, SEL, NSTouchBar *, NSTouchBarItemIdentifier);
        PresentFn fn = (PresentFn)[tbClass methodForSelector:standardSel];
        fn(tbClass, standardSel, bar, kHandySystemTrayId);
        return YES;
    }
    return NO;
}

static void HandyDismissModalTouchBar(NSTouchBar *bar) {
    if (!bar) return;
    Class tbClass = [NSTouchBar class];
    SEL dismissSel = NSSelectorFromString(@"dismissSystemModalTouchBar:");
    if ([tbClass respondsToSelector:dismissSel]) {
        typedef void (*DismissFn)(id, SEL, NSTouchBar *);
        DismissFn fn = (DismissFn)[tbClass methodForSelector:dismissSel];
        fn(tbClass, dismissSel, bar);
    }
}

// ============================================================================
// 60 FPS OLED Visualizer View
// ============================================================================

@interface HandyTouchBarCanvasView : NSView
@property (nonatomic, assign) int32_t visualState;
@property (nonatomic, assign) double phase;
@property (nonatomic, assign) double fadeAlpha;
@property (nonatomic, assign) double smoothEnergy;
@end

@implementation HandyTouchBarCanvasView {
    float _smoothBins[16];
}

- (instancetype)initWithFrame:(NSRect)frameRect {
    self = [super initWithFrame:frameRect];
    if (self) {
        _visualState = HANDY_TB_HIDDEN;
        _phase = 0.0;
        _fadeAlpha = 0.0;
        _smoothEnergy = 0.0;
        memset(_smoothBins, 0, sizeof(_smoothBins));
        self.wantsLayer = YES;
        self.layer.backgroundColor = [NSColor blackColor].CGColor;
    }
    return self;
}

- (BOOL)isOpaque {
    return YES;
}

- (void)resetAnimation {
    _fadeAlpha = 0.0;
    _smoothEnergy = 0.0;
    memset(_smoothBins, 0, sizeof(_smoothBins));
}

- (void)tick:(double)dt {
    _phase += dt;
    if (_fadeAlpha < 1.0) {
        _fadeAlpha = fmin(1.0, _fadeAlpha + dt * 6.0);
    }

    float raw[16] = {0};
    size_t count = 0;
    os_unfair_lock_lock(&gLevelsLock);
    count = gRawLevelCount;
    if (count > 16) count = 16;
    if (count > 0) {
        memcpy(raw, gRawLevels, count * sizeof(float));
    }
    os_unfair_lock_unlock(&gLevelsLock);

    double energySum = 0.0;
    for (int i = 0; i < 16; i++) {
        float target = (i < (int)count) ? fmaxf(0.0f, fminf(1.0f, raw[i])) : 0.0f;
        // Boost vocal mids slightly so normal conversational speech looks vibrant.
        float boosted = powf(target, 0.72f);
        float alpha = (boosted > _smoothBins[i]) ? 0.45f : 0.14f;
        _smoothBins[i] += (boosted - _smoothBins[i]) * alpha;
        energySum += _smoothBins[i];
    }
    double avgEnergy = energySum / 16.0;
    double eAlpha = (avgEnergy > _smoothEnergy) ? 0.40 : 0.12;
    _smoothEnergy += (avgEnergy - _smoothEnergy) * eAlpha;

    [self setNeedsDisplay:YES];
}

// Helper: draw a glowing multi-pass aurora wave ribbon across the full OLED width.
- (void)drawRibbonInContext:(CGContextRef)ctx
                      width:(CGFloat)w
                     height:(CGFloat)h
                        r:(CGFloat)r g:(CGFloat)g b:(CGFloat)b
                  baseAlpha:(CGFloat)baseAlpha
                       freq:(double)freq
                      speed:(double)speed
                  phaseOff:(double)phaseOff
                  amplitude:(CGFloat)amp
                  coreWidth:(CGFloat)coreW
                  glowWidth:(CGFloat)glowW
                   useBins:(BOOL)useBins {
    const int steps = 120;
    CGMutablePathRef path = CGPathCreateMutable();
    CGFloat midY = h * 0.5;

    for (int i = 0; i <= steps; i++) {
        double u = (double)i / (double)steps;
        CGFloat x = (CGFloat)(u * w);

        // Smooth Hann-like edge taper so the wave melts into OLED black at both ends.
        double env = pow(sin(M_PI * u), 1.55);

        double localMod = 1.0;
        if (useBins) {
            // Map distance from center into the 16 FFT buckets (bass in center, highs outward).
            double distFromCenter = fabs(u - 0.5) * 2.0; // 0..1
            int binIdx = (int)(distFromCenter * 15.0);
            if (binIdx < 0) binIdx = 0;
            if (binIdx > 15) binIdx = 15;
            localMod = 0.55 + 1.15 * (double)_smoothBins[binIdx];
        }

        double wave =
            sin(u * M_PI * freq + _phase * speed + phaseOff) * 0.65 +
            sin(u * M_PI * (freq * 1.85) - _phase * (speed * 1.35) + phaseOff * 1.7) * 0.35;

        CGFloat y = midY + (CGFloat)(wave * env * localMod * amp);
        if (i == 0) {
            CGPathMoveToPoint(path, NULL, x, y);
        } else {
            CGPathAddLineToPoint(path, NULL, x, y);
        }
    }

    // Pass 1: Wide soft OLED bloom halo
    CGContextSaveGState(ctx);
    CGContextAddPath(ctx, path);
    CGContextSetRGBStrokeColor(ctx, r, g, b, baseAlpha * 0.24 * _fadeAlpha);
    CGContextSetLineWidth(ctx, glowW * 2.2);
    CGContextSetLineCap(ctx, kCGLineCapRound);
    CGContextSetLineJoin(ctx, kCGLineJoinRound);
    CGContextStrokePath(ctx);

    // Pass 2: Medium neon glow
    CGContextAddPath(ctx, path);
    CGContextSetRGBStrokeColor(ctx, r, g, b, baseAlpha * 0.52 * _fadeAlpha);
    CGContextSetLineWidth(ctx, glowW);
    CGContextStrokePath(ctx);

    // Pass 3: Crisp luminous hot core
    CGContextAddPath(ctx, path);
    CGContextSetRGBStrokeColor(
        ctx,
        fmin(1.0, r + 0.35),
        fmin(1.0, g + 0.35),
        fmin(1.0, b + 0.35),
        baseAlpha * 0.96 * _fadeAlpha
    );
    CGContextSetLineWidth(ctx, coreW);
    CGContextStrokePath(ctx);
    CGContextRestoreGState(ctx);

    CGPathRelease(path);
}

- (void)drawRecordingInContext:(CGContextRef)ctx width:(CGFloat)w height:(CGFloat)h {
    CGFloat midY = h * 0.5;
    double breathe = 0.5 + 0.5 * sin(_phase * 3.0);
    double energy = _smoothEnergy;

    // 1. Subtle center-mirrored glowing FFT micro-bars along the spine
    const int halfBars = 16;
    CGFloat centerRegion = w * 0.52;
    CGFloat barSpacing = centerRegion / (CGFloat)(halfBars * 2);
    CGFloat barW = fmax(2.0, barSpacing * 0.42);

    for (int i = 0; i < halfBars; i++) {
        double binVal = (double)_smoothBins[i];
        double idle = 0.06 + 0.05 * sin(_phase * 2.6 + i * 0.45);
        double level = fmax(idle, binVal);
        double taper = 1.0 - ((double)i / (double)halfBars) * 0.55;
        CGFloat barH = (CGFloat)(level * taper * (h * 0.76));
        if (barH < 2.5) barH = 2.5;

        double tColor = (double)i / (double)(halfBars - 1);
        // Gradient: hot coral-pink (center) -> violet -> electric cyan (outer)
        CGFloat r = (CGFloat)(1.0 * (1.0 - tColor) + 0.05 * tColor);
        CGFloat g = (CGFloat)(0.22 * (1.0 - tColor) + 0.85 * tColor);
        CGFloat b = (CGFloat)(0.52 * (1.0 - tColor) + 1.0 * tColor);
        CGFloat alpha = (CGFloat)((0.20 + 0.48 * level) * _fadeAlpha);

        CGFloat offset = ((CGFloat)i + 0.5) * barSpacing;
        CGFloat xs[2] = { w * 0.5 - offset - barW * 0.5, w * 0.5 + offset - barW * 0.5 };
        for (int side = 0; side < 2; side++) {
            CGRect barRect = CGRectMake(xs[side], midY - barH * 0.5, barW, barH);
            CGPathRef pill = CGPathCreateWithRoundedRect(barRect, barW * 0.5, barW * 0.5, NULL);
            CGContextAddPath(ctx, pill);
            CGContextSetRGBFillColor(ctx, r, g, b, alpha);
            CGContextFillPath(ctx);
            CGPathRelease(pill);
        }
    }

    // 2. Three additive Siri/Aurora glowing ribbons
    CGContextSetBlendMode(ctx, kCGBlendModePlusLighter);

    CGFloat ampPrimary = (CGFloat)(3.2 + breathe * 1.4 + energy * (h * 0.46));
    CGFloat ampSecond  = (CGFloat)(2.6 + breathe * 1.1 + energy * (h * 0.38));
    CGFloat ampThird   = (CGFloat)(2.2 + breathe * 0.9 + energy * (h * 0.33));

    // Coral / Hot Pink primary vocal wave
    [self drawRibbonInContext:ctx width:w height:h
                            r:1.0 g:0.18 b:0.47 baseAlpha:0.95
                         freq:3.6 speed:5.2 phaseOff:0.0
                    amplitude:ampPrimary coreWidth:1.8 glowWidth:4.8
                      useBins:YES];

    // Electric Violet harmonic wave
    [self drawRibbonInContext:ctx width:w height:h
                            r:0.56 g:0.27 b:1.0 baseAlpha:0.88
                         freq:4.8 speed:-4.1 phaseOff:2.1
                    amplitude:ampSecond coreWidth:1.5 glowWidth:4.4
                      useBins:YES];

    // Neon Cyan crisp high-frequency wave
    [self drawRibbonInContext:ctx width:w height:h
                            r:0.0 g:0.90 b:1.0 baseAlpha:0.82
                         freq:6.2 speed:6.4 phaseOff:4.2
                    amplitude:ampThird coreWidth:1.3 glowWidth:3.8
                      useBins:YES];

    CGContextSetBlendMode(ctx, kCGBlendModeNormal);

    // 3. Minimal pulsing live recording indicator dot on far left
    CGFloat dotX = 18.0;
    CGFloat dotR = (CGFloat)(3.2 + 0.8 * breathe + 1.0 * energy);
    CGContextSetRGBFillColor(ctx, 1.0, 0.20, 0.35, (0.28 + 0.25 * breathe) * _fadeAlpha);
    CGContextFillEllipseInRect(ctx, CGRectMake(dotX - dotR * 2.0, midY - dotR * 2.0, dotR * 4.0, dotR * 4.0));
    CGContextSetRGBFillColor(ctx, 1.0, 0.28, 0.40, 0.95 * _fadeAlpha);
    CGContextFillEllipseInRect(ctx, CGRectMake(dotX - dotR, midY - dotR, dotR * 2.0, dotR * 2.0));
}

- (void)drawTranscribingInContext:(CGContextRef)ctx width:(CGFloat)w height:(CGFloat)h {
    CGFloat midY = h * 0.5;
    CGContextSetBlendMode(ctx, kCGBlendModePlusLighter);

    // Base thin horizon line
    CGContextSetRGBStrokeColor(ctx, 0.0, 0.72, 1.0, 0.16 * _fadeAlpha);
    CGContextSetLineWidth(ctx, 1.5);
    CGContextMoveToPoint(ctx, w * 0.04, midY);
    CGContextAddLineToPoint(ctx, w * 0.96, midY);
    CGContextStrokePath(ctx);

    // Sweeping RTX warp comet (ping-pong smooth ease)
    double pos = 0.5 + 0.44 * sin(_phase * 4.4);
    CGFloat cx = (CGFloat)(pos * w);
    CGFloat trailW = w * 0.24;

    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    CGFloat comps[] = {
        0.0, 0.95, 1.0, 0.95 * _fadeAlpha,
        0.22, 0.52, 1.0, 0.48 * _fadeAlpha,
        0.0, 0.25, 0.85, 0.0
    };
    CGFloat locs[] = { 0.0, 0.45, 1.0 };
    CGGradientRef grad = CGGradientCreateWithColorComponents(cs, comps, locs, 3);

    CGContextSaveGState(ctx);
    CGContextTranslateCTM(ctx, cx, midY);
    CGContextScaleCTM(ctx, trailW / 12.0, 1.0);
    CGContextDrawRadialGradient(
        ctx, grad,
        CGPointZero, 0.0,
        CGPointZero, 12.0,
        0
    );
    CGContextRestoreGState(ctx);

    CGGradientRelease(grad);
    CGColorSpaceRelease(cs);

    // Fast flowing cyan & blue liquid wave
    [self drawRibbonInContext:ctx width:w height:h
                            r:0.0 g:0.92 b:1.0 baseAlpha:0.90
                         freq:5.0 speed:9.0 phaseOff:0.0
                    amplitude:(CGFloat)(h * 0.26) coreWidth:1.6 glowWidth:4.5
                      useBins:NO];
    [self drawRibbonInContext:ctx width:w height:h
                            r:0.25 g:0.50 b:1.0 baseAlpha:0.75
                         freq:3.2 speed:-7.0 phaseOff:1.8
                    amplitude:(CGFloat)(h * 0.22) coreWidth:1.3 glowWidth:4.0
                      useBins:NO];

    CGContextSetBlendMode(ctx, kCGBlendModeNormal);
}

- (void)drawProcessingInContext:(CGContextRef)ctx width:(CGFloat)w height:(CGFloat)h {
    CGContextSetBlendMode(ctx, kCGBlendModePlusLighter);

    double pulse = 0.72 + 0.28 * sin(_phase * 4.2);

    // AI Aurora: Violet + Magenta + Sky Cyan flowing plasma
    [self drawRibbonInContext:ctx width:w height:h
                            r:0.68 g:0.30 b:1.0 baseAlpha:0.92
                         freq:3.2 speed:4.5 phaseOff:0.0
                    amplitude:(CGFloat)(h * 0.30 * pulse) coreWidth:1.8 glowWidth:5.2
                      useBins:NO];
    [self drawRibbonInContext:ctx width:w height:h
                            r:0.95 g:0.25 b:0.68 baseAlpha:0.86
                         freq:4.5 speed:-3.8 phaseOff:2.2
                    amplitude:(CGFloat)(h * 0.26 * pulse) coreWidth:1.5 glowWidth:4.6
                      useBins:NO];
    [self drawRibbonInContext:ctx width:w height:h
                            r:0.22 g:0.78 b:1.0 baseAlpha:0.75
                         freq:6.0 speed:5.6 phaseOff:4.0
                    amplitude:(CGFloat)(h * 0.20) coreWidth:1.2 glowWidth:3.8
                      useBins:NO];

    CGContextSetBlendMode(ctx, kCGBlendModeNormal);
}

- (void)drawRect:(NSRect)dirtyRect {
    CGContextRef ctx = [[NSGraphicsContext currentContext] CGContext];
    if (!ctx) return;

    CGFloat w = self.bounds.size.width;
    CGFloat h = self.bounds.size.height;

    // Pure OLED black canvas
    CGContextSetRGBFillColor(ctx, 0.0, 0.0, 0.0, 1.0);
    CGContextFillRect(ctx, self.bounds);

    if (w < 10.0 || h < 4.0) return;

    switch (_visualState) {
        case HANDY_TB_RECORDING:
            [self drawRecordingInContext:ctx width:w height:h];
            break;
        case HANDY_TB_TRANSCRIBING:
            [self drawTranscribingInContext:ctx width:w height:h];
            break;
        case HANDY_TB_PROCESSING:
            [self drawProcessingInContext:ctx width:w height:h];
            break;
        default:
            break;
    }
}

@end

// ============================================================================
// Controller Singleton (main thread only)
// ============================================================================

@interface HandyTouchBarController : NSObject <NSTouchBarDelegate>
@property (nonatomic, strong) NSTouchBar *touchBar;
@property (nonatomic, strong) HandyTouchBarCanvasView *canvasView;
@property (nonatomic, strong) NSTimer *timer;
@property (nonatomic, assign) BOOL isPresented;
@property (nonatomic, assign) int32_t currentState;
@property (nonatomic, assign) CFTimeInterval lastTickTime;
@end

@implementation HandyTouchBarController

+ (instancetype)shared {
    static HandyTouchBarController *instance = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        instance = [[HandyTouchBarController alloc] init];
    });
    return instance;
}

- (void)ensureTouchBar {
    if (self.touchBar) return;

    HandyDisableCloseBox();

    self.canvasView = [[HandyTouchBarCanvasView alloc] initWithFrame:NSMakeRect(0, 0, 1000, 30)];
    self.canvasView.translatesAutoresizingMaskIntoConstraints = NO;
    // Allow stretching across the full Touch Bar width while fixed to 30pt height.
    [self.canvasView.heightAnchor constraintEqualToConstant:30.0].active = YES;
    NSLayoutConstraint *widthPref = [self.canvasView.widthAnchor constraintEqualToConstant:1085.0];
    widthPref.priority = NSLayoutPriorityDefaultLow;
    widthPref.active = YES;

    self.touchBar = [[NSTouchBar alloc] init];
    self.touchBar.delegate = self;
    self.touchBar.defaultItemIdentifiers = @[kHandyTouchBarItemId];
}

- (nullable NSTouchBarItem *)touchBar:(NSTouchBar *)touchBar
                makeItemForIdentifier:(NSTouchBarItemIdentifier)identifier {
    if ([identifier isEqualToString:kHandyTouchBarItemId]) {
        NSCustomTouchBarItem *item = [[NSCustomTouchBarItem alloc] initWithIdentifier:identifier];
        item.view = self.canvasView;
        return item;
    }
    return nil;
}

- (void)startTimerIfNeeded {
    if (self.timer) return;
    self.lastTickTime = CACurrentMediaTime();
    __weak HandyTouchBarController *weakSelf = self;
    self.timer = [NSTimer timerWithTimeInterval:(1.0 / 60.0)
                                        repeats:YES
                                          block:^(__unused NSTimer *t) {
        HandyTouchBarController *strongSelf = weakSelf;
        if (!strongSelf) return;
        CFTimeInterval now = CACurrentMediaTime();
        double dt = now - strongSelf.lastTickTime;
        strongSelf.lastTickTime = now;
        if (dt < 0.001) dt = 0.001;
        if (dt > 0.05) dt = 0.05;
        [strongSelf.canvasView tick:dt];
    }];
    [[NSRunLoop mainRunLoop] addTimer:self.timer forMode:NSRunLoopCommonModes];
}

- (void)stopTimer {
    if (self.timer) {
        [self.timer invalidate];
        self.timer = nil;
    }
}

- (void)applyStateOnMain:(int32_t)state {
    if (state == HANDY_TB_HIDDEN) {
        self.currentState = HANDY_TB_HIDDEN;
        [self stopTimer];
        if (self.isPresented && self.touchBar) {
            HandyDismissModalTouchBar(self.touchBar);
            self.isPresented = NO;
        }
        return;
    }

    [self ensureTouchBar];
    BOOL wasHidden = !self.isPresented;
    self.currentState = state;
    self.canvasView.visualState = state;
    if (wasHidden) {
        [self.canvasView resetAnimation];
        if (HandyPresentModalTouchBar(self.touchBar)) {
            self.isPresented = YES;
        }
    }
    [self startTimerIfNeeded];
    [self.canvasView setNeedsDisplay:YES];
}

@end

// ============================================================================
// C ABI for Rust
// ============================================================================

void handy_touchbar_set_state(int32_t state) {
    if ([NSThread isMainThread]) {
        [[HandyTouchBarController shared] applyStateOnMain:state];
    } else {
        dispatch_async(dispatch_get_main_queue(), ^{
            [[HandyTouchBarController shared] applyStateOnMain:state];
        });
    }
}

void handy_touchbar_update_levels(const float *levels, size_t len) {
    if (!levels || len == 0) return;
    if (len > 16) len = 16;
    os_unfair_lock_lock(&gLevelsLock);
    memcpy(gRawLevels, levels, len * sizeof(float));
    gRawLevelCount = len;
    os_unfair_lock_unlock(&gLevelsLock);
}
