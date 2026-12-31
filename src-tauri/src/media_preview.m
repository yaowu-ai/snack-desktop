#import <AVFoundation/AVFoundation.h>
#import <AVKit/AVKit.h>
#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#import <math.h>
#import <objc/runtime.h>
#import <stddef.h>
#import <stdint.h>
#import <string.h>

static const CGFloat kFallbackMaxWidth = 640.0;
static const CGFloat kFallbackMaxHeight = 480.0;
static const CGFloat kFallbackScreenRatio = 0.60;
static const CGFloat kLongSideScreenShortRatio = 0.88;
static const CGFloat kMinWindowWidth = 360.0;
static const CGFloat kMinWindowHeight = 304.0;
static const CGFloat kToolbarHeight = 44.0;
static const CGFloat kMinZoom = 0.25;
static const CGFloat kMaxZoom = 8.0;
static const CGFloat kZoomStep = 1.25;
static const CGFloat kWheelZoomStep = 1.15;
static const NSInteger kCenterStateVersion = 2;

// macOS 27.3+ AVKit regression workaround:
// AVDesktopPlayerViewContentView's `_mouseIsOverControlsView` can stay stuck at YES
// after the pointer leaves the floating control bar, preventing controls from auto-hiding.
static NSView *SnackFindViewMatchingIvar(NSView *root,
                                         Class targetCls,
                                         const char *ivarName,
                                         Ivar *ivarOut) {
  if (!root || !targetCls || !ivarName) return nil;
  if ([root isKindOfClass:targetCls]) {
    Ivar ivar = class_getInstanceVariable([root class], ivarName);
    if (ivar) {
      const char *encoding = ivar_getTypeEncoding(ivar);
      if (encoding && (strcmp(encoding, "B") == 0 || strcmp(encoding, "c") == 0)) {
        if (ivarOut) *ivarOut = ivar;
        return root;
      }
    }
  }
  for (NSView *subview in root.subviews) {
    NSView *found = SnackFindViewMatchingIvar(subview, targetCls, ivarName, ivarOut);
    if (found) return found;
  }
  return nil;
}

static NSView *SnackFindAVDesktopPlayerContentView(NSView *playerView, Ivar *ivarOut) {
  Class contentCls = NSClassFromString(@"AVDesktopPlayerViewContentView");
  if (!contentCls) return nil;
  return SnackFindViewMatchingIvar(playerView, contentCls, "_mouseIsOverControlsView", ivarOut);
}

static BOOL SnackReadBoolIvar(id obj, Ivar ivar) {
  ptrdiff_t offset = ivar_getOffset(ivar);
  const char *encoding = ivar_getTypeEncoding(ivar);
  uint8_t *ptr = ((uint8_t *)(__bridge void *)obj) + offset;
  if (encoding && strcmp(encoding, "B") == 0) {
    return (*(bool *)ptr) ? YES : NO;
  }
  return (*(signed char *)ptr) != 0;
}

static void SnackWriteBoolIvar(id obj, Ivar ivar, BOOL value) {
  ptrdiff_t offset = ivar_getOffset(ivar);
  const char *encoding = ivar_getTypeEncoding(ivar);
  uint8_t *ptr = ((uint8_t *)(__bridge void *)obj) + offset;
  if (encoding && strcmp(encoding, "B") == 0) {
    *(bool *)ptr = value ? true : false;
  } else {
    *(signed char *)ptr = value ? 1 : 0;
  }
}

static BOOL SnackIsControlsHitView(NSView *hitView, NSView *stopAncestor) {
  static NSArray<NSString *> *controlClassTokens = nil;
  static dispatch_once_t onceToken;
  dispatch_once(&onceToken, ^{
    controlClassTokens = @[
      @"Control",
      @"Button",
      @"Scrubber",
      @"Slider",
      @"Transport",
      @"Timeline",
      @"Volume",
      @"Glass",
      @"VisualEffect",
      @"Floating",
      @"Menu",
      @"Popover",
      @"Trim",
      @"Bar",
      @"HUD",
      @"Legible",
      @"MediaSelection",
      @"RoutePicker",
    ];
  });

  NSView *view = hitView;
  while (view && view != stopAncestor) {
    if ([view isKindOfClass:[NSControl class]]) {
      return YES;
    }
    NSString *clsName = NSStringFromClass([view class]);
    for (NSString *token in controlClassTokens) {
      if ([clsName containsString:token]) {
        return YES;
      }
    }
    view = view.superview;
  }
  return NO;
}

@interface SnackFloatingButton : NSButton
@property(nonatomic, assign) BOOL isNavCircle;
@property(nonatomic, assign) BOOL isHovered;
- (void)refreshAppearance;
@end

@implementation SnackFloatingButton

- (instancetype)initWithFrame:(NSRect)frameRect {
  self = [super initWithFrame:frameRect];
  if (self) {
    self.wantsLayer = YES;
    self.bordered = NO;
    self.bezelStyle = NSBezelStyleRecessed;
    self.contentTintColor = [NSColor colorWithWhite:0.95 alpha:1.0];
  }
  return self;
}

- (void)updateTrackingAreas {
  [super updateTrackingAreas];
  for (NSTrackingArea *area in self.trackingAreas) {
    [self removeTrackingArea:area];
  }
  NSTrackingAreaOptions opts = NSTrackingMouseEnteredAndExited |
                               NSTrackingActiveInActiveApp |
                               NSTrackingInVisibleRect;
  NSTrackingArea *area = [[NSTrackingArea alloc] initWithRect:NSZeroRect
                                                      options:opts
                                                        owner:self
                                                     userInfo:nil];
  [self addTrackingArea:area];
}

- (void)mouseEntered:(NSEvent *)event {
  self.isHovered = YES;
  [self refreshAppearance];
}

- (void)mouseExited:(NSEvent *)event {
  self.isHovered = NO;
  [self refreshAppearance];
}

- (void)setEnabled:(BOOL)enabled {
  [super setEnabled:enabled];
  if (!enabled) {
    self.isHovered = NO;
  }
  [self refreshAppearance];
  [self.window invalidateCursorRectsForView:self];
}

- (void)resetCursorRects {
  if (self.isEnabled) {
    [self addCursorRect:self.bounds cursor:[NSCursor pointingHandCursor]];
  }
}

- (void)refreshAppearance {
  if (!self.layer) return;
  if (self.isNavCircle) {
    self.layer.cornerRadius = 22.0;
    self.layer.masksToBounds = YES;
    self.layer.borderWidth = 1.0;
    self.layer.borderColor = [[NSColor colorWithWhite:1.0 alpha:0.20] CGColor];
    self.layer.backgroundColor =
        [(self.isHovered && self.isEnabled
              ? [NSColor colorWithRed:48.0 / 255.0 green:48.0 / 255.0 blue:54.0 / 255.0 alpha:0.88]
              : [NSColor colorWithRed:32.0 / 255.0 green:32.0 / 255.0 blue:36.0 / 255.0 alpha:0.72])
            CGColor];
    self.alphaValue = self.isEnabled ? 1.0 : 0.28;
  } else {
    self.layer.cornerRadius = 14.0;
    self.layer.masksToBounds = YES;
    self.layer.backgroundColor =
        [(self.isHovered && self.isEnabled
              ? [NSColor colorWithWhite:1.0 alpha:0.14]
              : [NSColor clearColor]) CGColor];
    self.alphaValue = self.isEnabled ? 1.0 : 0.35;
  }
}

@end

@interface SnackCenteredClipView : NSClipView
@end

@implementation SnackCenteredClipView
- (NSRect)constrainBoundsRect:(NSRect)proposedBounds {
  NSRect rect = [super constrainBoundsRect:proposedBounds];
  NSView *doc = self.documentView;
  if (!doc) return rect;
  NSRect docFrame = doc.frame;
  if (rect.size.width > docFrame.size.width) {
    rect.origin.x = floor((docFrame.size.width - rect.size.width) * 0.5);
  }
  if (rect.size.height > docFrame.size.height) {
    rect.origin.y = floor((docFrame.size.height - rect.size.height) * 0.5);
  }
  return rect;
}

- (void)setFrameSize:(NSSize)newSize {
  [super setFrameSize:newSize];
  NSRect constrained = [self constrainBoundsRect:self.bounds];
  if (!NSEqualPoints(constrained.origin, self.bounds.origin)) {
    [self scrollToPoint:constrained.origin];
  }
}
@end

@interface SnackImageScrollView : NSScrollView
@property(nonatomic, assign) NSPoint dragStartPoint;
@property(nonatomic, assign) NSPoint dragStartOrigin;
@property(nonatomic, assign) BOOL isDraggingImage;
@property(nonatomic, copy) void (^onDoubleClick)(void);
@end

@implementation SnackImageScrollView
- (void)mouseDown:(NSEvent *)event {
  if (event.clickCount == 2 && self.onDoubleClick) {
    self.onDoubleClick();
    return;
  }
  if (self.magnification > 1.01) {
    self.isDraggingImage = YES;
    self.dragStartPoint = event.locationInWindow;
    self.dragStartOrigin = self.contentView.bounds.origin;
    [[NSCursor closedHandCursor] push];
    return;
  }
  [super mouseDown:event];
}

- (void)mouseDragged:(NSEvent *)event {
  if (self.isDraggingImage) {
    NSPoint current = event.locationInWindow;
    CGFloat scale = self.magnification > 0.01 ? self.magnification : 1.0;
    CGFloat dx = (current.x - self.dragStartPoint.x) / scale;
    CGFloat dy = (current.y - self.dragStartPoint.y) / scale;
    NSPoint nextOrigin = NSMakePoint(self.dragStartOrigin.x - dx, self.dragStartOrigin.y - dy);
    [self.contentView scrollToPoint:nextOrigin];
    [self reflectScrolledClipView:self.contentView];
    return;
  }
  [super mouseDragged:event];
}

- (void)mouseUp:(NSEvent *)event {
  if (self.isDraggingImage) {
    self.isDraggingImage = NO;
    [NSCursor pop];
    return;
  }
  [super mouseUp:event];
}

- (void)scrollWheel:(NSEvent *)event {
  NSEventModifierFlags mods =
      event.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagOption);
  if (!event.hasPreciseScrollingDeltas || mods != 0) {
    CGFloat delta = event.scrollingDeltaY;
    if (fabs(delta) < 0.001) return;
    CGFloat factor = delta > 0.0 ? kWheelZoomStep : (1.0 / kWheelZoomStep);
    CGFloat next = MIN(kMaxZoom, MAX(kMinZoom, self.magnification * factor));
    NSView *doc = self.documentView;
    if (doc && next > 1.01) {
      NSPoint docPoint = [doc convertPoint:event.locationInWindow fromView:nil];
      [self setMagnification:next centeredAtPoint:docPoint];
    } else {
      self.magnification = next;
    }
    return;
  }
  [super scrollWheel:event];
}
@end

@protocol SnackMediaKeyHandler <NSObject>
- (void)handleZoomIn;
- (void)handleZoomOut;
- (void)handleZoomReset;
- (void)handleSave;
- (void)handleClose;
- (void)handleNavigate:(NSInteger)direction;
- (BOOL)hasGallery;
- (BOOL)isShowingVideo;
@end

@interface SnackMediaPreviewWindow : NSWindow
@property(nonatomic, weak) id<SnackMediaKeyHandler> keyHandler;
@end

@implementation SnackMediaPreviewWindow
- (void)cancelOperation:(id)sender {
  if ((self.styleMask & NSWindowStyleMaskFullScreen) != 0) {
    [self toggleFullScreen:nil];
    return;
  }
  [self.keyHandler handleClose];
}

- (void)sendEvent:(NSEvent *)event {
  if (event.type == NSEventTypeKeyDown && !self.attachedSheet) {
    NSEventModifierFlags mods =
        event.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagOption |
                               NSEventModifierFlagControl | NSEventModifierFlagShift);
    if ((mods & (NSEventModifierFlagCommand | NSEventModifierFlagOption |
                 NSEventModifierFlagControl)) == 0) {
      NSString *chars = event.charactersIgnoringModifiers.lowercaseString;
      if (mods == 0) {
        if (event.keyCode == 53) { // Escape
          if ((self.styleMask & NSWindowStyleMaskFullScreen) != 0) {
            [super sendEvent:event];
            return;
          }
          [self.keyHandler handleClose];
          return;
        }
        if ((event.keyCode == 123 || event.keyCode == 124) && [self.keyHandler hasGallery]) {
          [self.keyHandler handleNavigate:event.keyCode == 123 ? -1 : 1];
          return;
        }
        if (![self.keyHandler isShowingVideo]) {
          if ([chars isEqualToString:@"-"]) {
            [self.keyHandler handleZoomOut];
            return;
          }
          if ([chars isEqualToString:@"0"]) {
            [self.keyHandler handleZoomReset];
            return;
          }
          if ([chars isEqualToString:@"="] || [chars isEqualToString:@"+"]) {
            [self.keyHandler handleZoomIn];
            return;
          }
        }
      } else if (mods == NSEventModifierFlagShift && ![self.keyHandler isShowingVideo]) {
        if ([chars isEqualToString:@"+"] || [event.characters isEqualToString:@"+"]) {
          [self.keyHandler handleZoomIn];
          return;
        }
      }
    }
  }
  [super sendEvent:event];
}

- (BOOL)performKeyEquivalent:(NSEvent *)event {
  if (event.type != NSEventTypeKeyDown || self.attachedSheet) {
    return [super performKeyEquivalent:event];
  }
  NSEventModifierFlags mods =
      event.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagOption |
                             NSEventModifierFlagControl | NSEventModifierFlagShift);
  NSString *chars = event.charactersIgnoringModifiers.lowercaseString;
  if (mods == NSEventModifierFlagCommand ||
      mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift)) {
    if (mods == NSEventModifierFlagCommand && [chars isEqualToString:@"w"]) {
      [self.keyHandler handleClose];
      return YES;
    }
    if ([chars isEqualToString:@"="] || [chars isEqualToString:@"+"] ||
        [event.characters isEqualToString:@"+"]) {
      [self.keyHandler handleZoomIn];
      return YES;
    }
    if (mods == NSEventModifierFlagCommand && [chars isEqualToString:@"-"]) {
      [self.keyHandler handleZoomOut];
      return YES;
    }
    if (mods == NSEventModifierFlagCommand && [chars isEqualToString:@"0"]) {
      [self.keyHandler handleZoomReset];
      return YES;
    }
    if (mods == NSEventModifierFlagCommand && [chars isEqualToString:@"s"]) {
      [self.keyHandler handleSave];
      return YES;
    }
  }
  if (mods == 0 && event.keyCode == 53 && (self.styleMask & NSWindowStyleMaskFullScreen) == 0) {
    [self.keyHandler handleClose];
    return YES;
  }
  return [super performKeyEquivalent:event];
}
@end

@interface SnackMediaPreviewController : NSObject <NSWindowDelegate, SnackMediaKeyHandler>
- (void)updateGalleryLength:(uint32_t)length index:(uint32_t)index;
- (void)updateGalleryNavigationButtons;
@property(nonatomic, strong) SnackMediaPreviewWindow *window;
@property(nonatomic, strong) NSView *toolbarBar;
@property(nonatomic, strong) NSView *stageView;
@property(nonatomic, strong) SnackImageScrollView *scrollView;
@property(nonatomic, strong) NSImageView *imageView;
@property(nonatomic, strong) AVPlayerView *playerView;
@property(nonatomic, weak) NSView *cachedPlayerContentView;
@property(nonatomic, assign) Ivar cachedMouseOverControlsIvar;
@property(nonatomic, strong) NSTimer *controlsHoverFixTimer;
@property(nonatomic, strong) id controlsHoverEventMonitor;
@property(nonatomic, assign) CFAbsoluteTime lastMouseButtonPressTime;
@property(nonatomic, assign) CFAbsoluteTime lastPointerActivityTime;
@property(nonatomic, strong) NSProgressIndicator *loadingSpinner;
@property(nonatomic, strong) NSTextField *errorLabel;
@property(nonatomic, strong) NSStackView *navStack;
@property(nonatomic, strong) NSTextField *galleryCounterLabel;
@property(nonatomic, strong) NSStackView *toolbarStack;
@property(nonatomic, strong) NSButton *zoomOutButton;
@property(nonatomic, strong) NSButton *zoomInButton;
@property(nonatomic, strong) NSButton *zoomResetButton;
@property(nonatomic, strong) NSButton *dockButton;
@property(nonatomic, assign) bool (*dockAction)(void);
@property(nonatomic, assign) void (*closeCallback)(uint64_t);
@property(nonatomic, assign) bool (*navigateAction)(int32_t);
@property(nonatomic, strong) NSButton *downloadButton;
@property(nonatomic, strong) NSButton *openExternalButton;
@property(nonatomic, strong) NSButton *previousButton;
@property(nonatomic, strong) NSButton *nextButton;
@property(nonatomic, assign) uint32_t galleryLength;
@property(nonatomic, assign) BOOL hasPrevious;
@property(nonatomic, assign) BOOL hasNext;
@property(nonatomic, strong) NSURL *currentFileURL;
// currentFileURL 是否位于本次预览独占的临时目录；为 NO 时（直接引用消息多媒体缓存文件）绝不删除其所在目录。
@property(nonatomic, assign) BOOL currentFileOwned;
@property(nonatomic, copy) NSString *suggestedFilename;
@property(nonatomic, copy) NSString *statePath;
@property(nonatomic, copy) NSString *loadFailedLabel;
@property(nonatomic, assign) uint64_t activeRequestId;
@property(nonatomic, assign) BOOL isVideo;
@property(nonatomic, assign) BOOL isLoading;
@property(nonatomic, assign) BOOL openedExternally;
@property(nonatomic, assign) BOOL isProgrammaticFrameChange;
@property(nonatomic, assign) BOOL hasCustomCenter;
@property(nonatomic, assign) NSPoint savedCenter;
@property(nonatomic, assign) BOOL centerLoadedFromDisk;
@property(nonatomic, assign) BOOL hasDimensionHint;
@property(nonatomic, assign) NSSize lastHintSize;
@property(nonatomic, weak) NSScreen *lastHostScreen;
@property(nonatomic, strong) NSTimer *saveBoundsTimer;
@property(nonatomic, strong) NSCountedSet<NSURL *> *retainedFolders;
@property(nonatomic, strong) NSMutableSet<NSURL *> *pendingCleanupFolders;
@end

@implementation SnackMediaPreviewController

- (instancetype)init {
  self = [super init];
  if (self) {
    _retainedFolders = [NSCountedSet set];
    _pendingCleanupFolders = [NSMutableSet set];
    _loadFailedLabel = @"Failed to load";
  }
  return self;
}

- (void)ensureWindow {
  if (self.window) return;

  NSWindowStyleMask style = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                            NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable |
                            NSWindowStyleMaskFullSizeContentView;
  NSRect initialRect = NSMakeRect(0, 0, kFallbackMaxWidth, kFallbackMaxHeight);
  SnackMediaPreviewWindow *win =
      [[SnackMediaPreviewWindow alloc] initWithContentRect:initialRect
                                                 styleMask:style
                                                   backing:NSBackingStoreBuffered
                                                     defer:NO];
  win.title = @"";
  win.titleVisibility = NSWindowTitleHidden;
  win.titlebarAppearsTransparent = YES;
  win.releasedWhenClosed = NO;
  win.minSize = NSMakeSize(kMinWindowWidth, kMinWindowHeight);
  win.backgroundColor = [NSColor colorWithWhite:0.08 alpha:1.0];
  win.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
  win.delegate = self;
  win.keyHandler = self;
  self.window = win;

  NSView *content = win.contentView;
  content.wantsLayer = YES;

  // Dedicated top toolbar region (separated from the preview stage below).
  NSView *toolbarBar = [[NSView alloc] initWithFrame:NSZeroRect];
  toolbarBar.translatesAutoresizingMaskIntoConstraints = NO;
  toolbarBar.wantsLayer = YES;
  toolbarBar.layer.backgroundColor = [[NSColor colorWithWhite:0.11 alpha:1.0] CGColor];
  [content addSubview:toolbarBar];
  self.toolbarBar = toolbarBar;

  NSView *toolbarDivider = [[NSView alloc] initWithFrame:NSZeroRect];
  toolbarDivider.translatesAutoresizingMaskIntoConstraints = NO;
  toolbarDivider.wantsLayer = YES;
  toolbarDivider.layer.backgroundColor = [[NSColor colorWithWhite:1.0 alpha:0.1] CGColor];
  [toolbarBar addSubview:toolbarDivider];

  // Dedicated preview stage region below the toolbar, clipping zoomed images.
  NSView *stageView = [[NSView alloc] initWithFrame:NSZeroRect];
  stageView.translatesAutoresizingMaskIntoConstraints = NO;
  stageView.wantsLayer = YES;
  stageView.layer.masksToBounds = YES;
  stageView.layer.backgroundColor = [[NSColor colorWithWhite:0.08 alpha:1.0] CGColor];
  [content addSubview:stageView];
  self.stageView = stageView;

  // Image scroll view (confined inside stageView)
  SnackImageScrollView *scroll = [[SnackImageScrollView alloc] initWithFrame:NSZeroRect];
  scroll.translatesAutoresizingMaskIntoConstraints = NO;
  scroll.drawsBackground = NO;
  scroll.hasHorizontalScroller = YES;
  scroll.hasVerticalScroller = YES;
  scroll.autohidesScrollers = YES;
  scroll.allowsMagnification = YES;
  scroll.minMagnification = kMinZoom;
  scroll.maxMagnification = kMaxZoom;

  SnackCenteredClipView *clip = [[SnackCenteredClipView alloc] initWithFrame:NSZeroRect];
  clip.drawsBackground = NO;
  scroll.contentView = clip;

  NSImageView *imgView = [[NSImageView alloc] initWithFrame:NSZeroRect];
  imgView.imageScaling = NSImageScaleProportionallyUpOrDown;
  imgView.animates = YES;
  scroll.documentView = imgView;

  __weak typeof(self) weakSelf = self;
  scroll.onDoubleClick = ^{
    __strong typeof(weakSelf) strongSelf = weakSelf;
    if (!strongSelf || strongSelf.isVideo || strongSelf.isLoading) return;
    if (strongSelf.scrollView.magnification > 1.05) {
      [strongSelf handleZoomReset];
    } else {
      [strongSelf.scrollView.animator setMagnification:2.0];
    }
  };

  [stageView addSubview:scroll];
  self.scrollView = scroll;
  self.imageView = imgView;

  // Centered loading indicator inside stageView
  NSProgressIndicator *spinner = [[NSProgressIndicator alloc] initWithFrame:NSZeroRect];
  spinner.translatesAutoresizingMaskIntoConstraints = NO;
  spinner.style = NSProgressIndicatorStyleSpinning;
  spinner.controlSize = NSControlSizeRegular;
  spinner.indeterminate = YES;
  spinner.displayedWhenStopped = NO;
  [stageView addSubview:spinner];
  self.loadingSpinner = spinner;

  // Centered error message label inside stageView
  NSTextField *errorLabel = [NSTextField labelWithString:@""];
  errorLabel.translatesAutoresizingMaskIntoConstraints = NO;
  errorLabel.textColor = [NSColor colorWithWhite:0.78 alpha:1.0];
  errorLabel.font = [NSFont systemFontOfSize:13.0 weight:NSFontWeightRegular];
  errorLabel.alignment = NSTextAlignmentCenter;
  errorLabel.lineBreakMode = NSLineBreakByWordWrapping;
  errorLabel.maximumNumberOfLines = 3;
  errorLabel.hidden = YES;
  [stageView addSubview:errorLabel];
  self.errorLabel = errorLabel;

  // Toolbar buttons (gallery navigation + actions all live inside toolbarBar)
  self.previousButton = [self makeToolbarButtonWithSymbol:@"chevron.left"
                                                 fallback:@"‹"
                                                   action:@selector(handlePrevious)];
  self.previousButton.hidden = YES;
  self.nextButton = [self makeToolbarButtonWithSymbol:@"chevron.right"
                                             fallback:@"›"
                                               action:@selector(handleNext)];
  self.nextButton.hidden = YES;

  NSTextField *counterLabel = [NSTextField labelWithString:@""];
  counterLabel.translatesAutoresizingMaskIntoConstraints = NO;
  counterLabel.textColor = [NSColor colorWithWhite:0.76 alpha:1.0];
  counterLabel.font = [NSFont monospacedDigitSystemFontOfSize:12.0 weight:NSFontWeightRegular];
  counterLabel.alignment = NSTextAlignmentCenter;
  counterLabel.hidden = YES;
  self.galleryCounterLabel = counterLabel;

  NSStackView *navStack = [NSStackView stackViewWithViews:@[
    self.previousButton,
    counterLabel,
    self.nextButton,
  ]];
  navStack.translatesAutoresizingMaskIntoConstraints = NO;
  navStack.orientation = NSUserInterfaceLayoutOrientationHorizontal;
  navStack.spacing = 4.0;
  navStack.hidden = YES;
  [toolbarBar addSubview:navStack];
  self.navStack = navStack;

  self.zoomOutButton = [self makeToolbarButtonWithSymbol:@"minus.magnifyingglass"
                                                fallback:@"-"
                                                  action:@selector(handleZoomOut)];
  self.zoomInButton = [self makeToolbarButtonWithSymbol:@"plus.magnifyingglass"
                                               fallback:@"+"
                                                 action:@selector(handleZoomIn)];
  self.zoomResetButton = [self makeToolbarButtonWithSymbol:@"1.magnifyingglass"
                                                  fallback:@"1:1"
                                                    action:@selector(handleZoomReset)];
  self.dockButton = [self makeToolbarButtonWithSymbol:@"sidebar.right"
                                             fallback:@"◧"
                                               action:@selector(handleDock)];
  self.downloadButton = [self makeToolbarButtonWithSymbol:@"arrow.down.to.line"
                                                 fallback:@"↓"
                                                   action:@selector(handleSave)];
  self.openExternalButton = [self makeToolbarButtonWithSymbol:@"arrow.up.forward.app"
                                                     fallback:@"↗"
                                                       action:@selector(handleOpenExternal)];

  NSStackView *stack = [NSStackView stackViewWithViews:@[
    self.zoomOutButton,
    self.zoomInButton,
    self.zoomResetButton,
    self.dockButton,
    self.downloadButton,
    self.openExternalButton,
  ]];
  stack.translatesAutoresizingMaskIntoConstraints = NO;
  stack.orientation = NSUserInterfaceLayoutOrientationHorizontal;
  stack.spacing = 4.0;
  [toolbarBar addSubview:stack];
  self.toolbarStack = stack;

  [NSLayoutConstraint activateConstraints:@[
    // Top toolbar bar (44pt high)
    [toolbarBar.leadingAnchor constraintEqualToAnchor:content.leadingAnchor],
    [toolbarBar.trailingAnchor constraintEqualToAnchor:content.trailingAnchor],
    [toolbarBar.topAnchor constraintEqualToAnchor:content.topAnchor],
    [toolbarBar.heightAnchor constraintEqualToConstant:kToolbarHeight],

    [toolbarDivider.leadingAnchor constraintEqualToAnchor:toolbarBar.leadingAnchor],
    [toolbarDivider.trailingAnchor constraintEqualToAnchor:toolbarBar.trailingAnchor],
    [toolbarDivider.bottomAnchor constraintEqualToAnchor:toolbarBar.bottomAnchor],
    [toolbarDivider.heightAnchor constraintEqualToConstant:1.0],

    // Clear macOS traffic-light buttons on the top-left (~78pt)
    [navStack.leadingAnchor constraintEqualToAnchor:toolbarBar.leadingAnchor constant:78.0],
    [navStack.centerYAnchor constraintEqualToAnchor:toolbarBar.centerYAnchor],
    [stack.trailingAnchor constraintEqualToAnchor:toolbarBar.trailingAnchor constant:-12.0],
    [stack.centerYAnchor constraintEqualToAnchor:toolbarBar.centerYAnchor],

    // Preview stage strictly below toolbarBar
    [stageView.leadingAnchor constraintEqualToAnchor:content.leadingAnchor],
    [stageView.trailingAnchor constraintEqualToAnchor:content.trailingAnchor],
    [stageView.topAnchor constraintEqualToAnchor:toolbarBar.bottomAnchor],
    [stageView.bottomAnchor constraintEqualToAnchor:content.bottomAnchor],

    [scroll.leadingAnchor constraintEqualToAnchor:stageView.leadingAnchor],
    [scroll.trailingAnchor constraintEqualToAnchor:stageView.trailingAnchor],
    [scroll.topAnchor constraintEqualToAnchor:stageView.topAnchor],
    [scroll.bottomAnchor constraintEqualToAnchor:stageView.bottomAnchor],

    [spinner.centerXAnchor constraintEqualToAnchor:stageView.centerXAnchor],
    [spinner.centerYAnchor constraintEqualToAnchor:stageView.centerYAnchor],
    [errorLabel.centerXAnchor constraintEqualToAnchor:stageView.centerXAnchor],
    [errorLabel.centerYAnchor constraintEqualToAnchor:stageView.centerYAnchor],
    [errorLabel.leadingAnchor constraintGreaterThanOrEqualToAnchor:stageView.leadingAnchor
                                                          constant:24.0],
    [errorLabel.trailingAnchor constraintLessThanOrEqualToAnchor:stageView.trailingAnchor
                                                        constant:-24.0],
  ]];
}

- (NSButton *)makeToolbarButtonWithSymbol:(NSString *)symbolName
                                 fallback:(NSString *)fallback
                                   action:(SEL)action {
  SnackFloatingButton *button = [[SnackFloatingButton alloc] initWithFrame:NSZeroRect];
  button.translatesAutoresizingMaskIntoConstraints = NO;
  button.isNavCircle = NO;
  button.target = self;
  button.action = action;

  NSImage *img = [NSImage imageWithSystemSymbolName:symbolName accessibilityDescription:fallback];
  if (img) {
    NSImageSymbolConfiguration *cfg =
        [NSImageSymbolConfiguration configurationWithPointSize:13.0
                                                        weight:NSFontWeightMedium];
    button.image = [img imageWithSymbolConfiguration:cfg];
    button.imagePosition = NSImageOnly;
  } else {
    button.title = fallback;
  }

  [NSLayoutConstraint activateConstraints:@[
    [button.widthAnchor constraintEqualToConstant:28.0],
    [button.heightAnchor constraintEqualToConstant:28.0],
  ]];
  [button refreshAppearance];
  return button;
}

- (SnackFloatingButton *)makeNavButtonWithSymbol:(NSString *)symbolName
                                        fallback:(NSString *)fallback
                                          action:(SEL)action {
  SnackFloatingButton *button = [[SnackFloatingButton alloc] initWithFrame:NSZeroRect];
  button.translatesAutoresizingMaskIntoConstraints = NO;
  button.isNavCircle = YES;
  button.target = self;
  button.action = action;
  button.hidden = YES;

  NSImage *img = [NSImage imageWithSystemSymbolName:symbolName accessibilityDescription:fallback];
  if (img) {
    NSImageSymbolConfiguration *cfg =
        [NSImageSymbolConfiguration configurationWithPointSize:17.0
                                                        weight:NSFontWeightSemibold];
    button.image = [img imageWithSymbolConfiguration:cfg];
    button.imagePosition = NSImageOnly;
  } else {
    button.title = fallback;
    button.font = [NSFont systemFontOfSize:24.0 weight:NSFontWeightRegular];
  }

  [NSLayoutConstraint activateConstraints:@[
    [button.widthAnchor constraintEqualToConstant:44.0],
    [button.heightAnchor constraintEqualToConstant:44.0],
  ]];
  [button refreshAppearance];
  return button;
}

- (BOOL)hasGallery {
  return self.galleryLength > 1;
}

- (BOOL)isShowingVideo {
  return self.isVideo;
}

- (void)handleDock {
  if (self.dockAction && self.dockAction()) [self.window close];
}

- (void)handlePrevious {
  [self handleNavigate:-1];
}

- (void)handleNext {
  [self handleNavigate:1];
}

- (void)handleNavigate:(NSInteger)direction {
  if (self.isLoading || !self.navigateAction) return;
  if ((direction < 0 && !self.hasPrevious) || (direction > 0 && !self.hasNext)) return;
  self.navigateAction((int32_t)direction);
}

- (void)updateGalleryLength:(uint32_t)length index:(uint32_t)index {
  self.galleryLength = length;
  self.hasPrevious = length > 0 && index > 0;
  self.hasNext = length > 0 && index + 1 < length;
  BOOL showNav = length > 1;
  self.navStack.hidden = !showNav;
  self.previousButton.hidden = !showNav;
  self.nextButton.hidden = !showNav;
  self.galleryCounterLabel.hidden = !showNav;
  self.galleryCounterLabel.stringValue =
      showNav ? [NSString stringWithFormat:@"%u / %u", index + 1, length] : @"";
  [self updateGalleryNavigationButtons];
}

- (void)updateGalleryNavigationButtons {
  self.previousButton.enabled = !self.isLoading && self.hasPrevious;
  self.nextButton.enabled = !self.isLoading && self.hasNext;
}

- (void)applyTooltipsWithOpenExternal:(NSString *)openExternal
                             download:(NSString *)download
                               zoomIn:(NSString *)zoomIn
                              zoomOut:(NSString *)zoomOut
                            zoomReset:(NSString *)zoomReset
                           loadFailed:(NSString *)loadFailed
                             previous:(NSString *)previous
                                 next:(NSString *)next {
  self.openExternalButton.toolTip = openExternal;
  self.downloadButton.toolTip = download;
  self.zoomInButton.toolTip = zoomIn;
  self.zoomOutButton.toolTip = zoomOut;
  self.zoomResetButton.toolTip = zoomReset;
  self.previousButton.toolTip = previous;
  self.previousButton.accessibilityLabel = previous;
  self.nextButton.toolTip = next;
  self.nextButton.accessibilityLabel = next;
  if (loadFailed.length > 0) {
    self.loadFailedLabel = loadFailed;
  }
}

#pragma mark - Sizing & Screen Positioning

- (NSScreen *)resolveHostScreenFromPointer:(void *)hostWindowPtr {
  if (hostWindowPtr) {
    NSWindow *hostWindow = (__bridge NSWindow *)hostWindowPtr;
    if (hostWindow.screen) {
      return hostWindow.screen;
    }
  }
  NSWindow *mainWin = [NSApp mainWindow];
  if (mainWin && mainWin != self.window && mainWin.screen) {
    return mainWin.screen;
  }
  if (self.lastHostScreen && [[NSScreen screens] containsObject:self.lastHostScreen]) {
    return self.lastHostScreen;
  }
  return [NSScreen mainScreen] ?: [[NSScreen screens] firstObject];
}

- (void)loadSavedCenterIfNeeded {
  if (self.centerLoadedFromDisk || self.statePath.length == 0) return;
  self.centerLoadedFromDisk = YES;
  NSData *data = [NSData dataWithContentsOfFile:self.statePath];
  if (!data) return;
  id parsed = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
  if (![parsed isKindOfClass:[NSDictionary class]]) return;
  NSDictionary *dict = (NSDictionary *)parsed;
  NSNumber *version = dict[@"version"];
  NSNumber *cx = dict[@"centerX"];
  NSNumber *cy = dict[@"centerY"];
  if (![version isKindOfClass:[NSNumber class]] || version.integerValue != kCenterStateVersion) {
    return;
  }
  if ([cx isKindOfClass:[NSNumber class]] && [cy isKindOfClass:[NSNumber class]] &&
      isfinite(cx.doubleValue) && isfinite(cy.doubleValue)) {
    self.hasCustomCenter = YES;
    self.savedCenter = NSMakePoint(cx.doubleValue, cy.doubleValue);
  }
}

- (NSScreen *)screenContainingPoint:(NSPoint)point {
  for (NSScreen *screen in [NSScreen screens]) {
    if (NSPointInRect(point, screen.frame)) {
      return screen;
    }
  }
  return nil;
}

- (NSSize)computeWindowSizeForMediaWidth:(CGFloat)mediaW
                                  height:(CGFloat)mediaH
                                onScreen:(NSScreen *)screen {
  NSRect visible = screen ? screen.visibleFrame : NSMakeRect(0, 0, 1440.0, 900.0);
  CGFloat vw = MAX(1.0, visible.size.width);
  CGFloat vh = MAX(1.0, visible.size.height);
  CGFloat minW = MIN(kMinWindowWidth, vw);
  CGFloat minH = MIN(kMinWindowHeight, vh);

  if (mediaW > 0.0 && mediaH > 0.0) {
    CGFloat screenShort = MIN(vw, vh);
    CGFloat mediaLong = MAX(mediaW, mediaH);
    CGFloat targetW = mediaW;
    CGFloat targetH = mediaH;
    if (mediaLong > screenShort && screenShort > 0.0) {
      CGFloat scale = (screenShort * kLongSideScreenShortRatio) / mediaLong;
      targetW = round(mediaW * scale);
      targetH = round(mediaH * scale);
    }
    targetW = MIN(vw, MAX(minW, targetW));
    targetH = MIN(vh, MAX(minH, targetH + kToolbarHeight));
    return NSMakeSize(targetW, targetH);
  }

  CGFloat fallbackW = MIN(vw, MAX(minW, MIN(kFallbackMaxWidth, round(vw * kFallbackScreenRatio))));
  CGFloat fallbackH = MIN(vh, MAX(minH, MIN(kFallbackMaxHeight, round(vh * kFallbackScreenRatio))));
  return NSMakeSize(fallbackW, fallbackH);
}

- (NSRect)clampFrame:(NSRect)frame toVisibleFrame:(NSRect)visible {
  if (frame.size.width > visible.size.width) {
    frame.size.width = visible.size.width;
  }
  if (frame.size.height > visible.size.height) {
    frame.size.height = visible.size.height;
  }
  CGFloat minX = NSMinX(visible);
  CGFloat maxX = MAX(minX, NSMaxX(visible) - frame.size.width);
  CGFloat minY = NSMinY(visible);
  CGFloat maxY = MAX(minY, NSMaxY(visible) - frame.size.height);
  frame.origin.x = round(MIN(MAX(frame.origin.x, minX), maxX));
  frame.origin.y = round(MIN(MAX(frame.origin.y, minY), maxY));
  return frame;
}

- (NSRect)targetFrameForMediaWidth:(CGFloat)mediaW
                            height:(CGFloat)mediaH
                        hostScreen:(NSScreen *)hostScreen {
  [self loadSavedCenterIfNeeded];

  NSScreen *targetScreen = nil;
  BOOL useAnchorCenter = NO;
  NSPoint anchorCenter = NSZeroPoint;

  if (self.hasCustomCenter) {
    NSScreen *matched = [self screenContainingPoint:self.savedCenter];
    if (matched) {
      targetScreen = matched;
      useAnchorCenter = YES;
      anchorCenter = self.savedCenter;
    }
  }

  if (!targetScreen) {
    targetScreen = hostScreen ?: [NSScreen mainScreen] ?: [[NSScreen screens] firstObject];
  }

  NSSize targetSize = [self computeWindowSizeForMediaWidth:mediaW
                                                    height:mediaH
                                                  onScreen:targetScreen];
  NSRect visible = targetScreen ? targetScreen.visibleFrame : NSMakeRect(100, 100, 1440, 900);

  NSRect frame;
  if (useAnchorCenter) {
    frame = NSMakeRect(round(anchorCenter.x - targetSize.width * 0.5),
                       round(anchorCenter.y - targetSize.height * 0.5),
                       targetSize.width,
                       targetSize.height);
    frame = [self clampFrame:frame toVisibleFrame:visible];
  } else {
    CGFloat x = floor(visible.origin.x + (visible.size.width - targetSize.width) * 0.5);
    CGFloat y = floor(visible.origin.y + (visible.size.height - targetSize.height) * 0.5);
    frame = NSMakeRect(x, y, targetSize.width, targetSize.height);
  }
  return frame;
}

- (void)applyProgrammaticFrame:(NSRect)frame {
  self.isProgrammaticFrameChange = YES;
  [self.window setFrame:frame display:YES animate:NO];
  self.isProgrammaticFrameChange = NO;
}

- (NSSize)pixelSizeForImage:(NSImage *)image {
  if (!image) return NSZeroSize;
  NSInteger maxW = 0;
  NSInteger maxH = 0;
  for (NSImageRep *rep in image.representations) {
    if (rep.pixelsWide > maxW && rep.pixelsHigh > maxH) {
      maxW = rep.pixelsWide;
      maxH = rep.pixelsHigh;
    }
  }
  if (maxW > 0 && maxH > 0) {
    return NSMakeSize((CGFloat)maxW, (CGFloat)maxH);
  }
  return image.size;
}

#pragma mark - Preview Lifecycle

- (BOOL)beginPreviewWithRequestId:(uint64_t)requestId
                         filename:(NSString *)filename
                        statePath:(NSString *)statePath
                          isVideo:(BOOL)isVideo
                        hintWidth:(uint32_t)hintWidth
                       hintHeight:(uint32_t)hintHeight
                   resizeForMedia:(BOOL)resizeForMedia
                    hostWindowPtr:(void *)hostWindowPtr {
  [self ensureWindow];
  [self cleanupCurrentMedia];

  self.activeRequestId = requestId;
  self.suggestedFilename = filename.length > 0 ? filename : (isVideo ? @"video.mp4" : @"image.png");
  self.statePath = statePath;
  self.isVideo = isVideo;
  self.isLoading = YES;
  [self updateGalleryNavigationButtons];
  self.openedExternally = NO;
  self.hasDimensionHint = (hintWidth > 0 && hintHeight > 0);
  self.lastHintSize = self.hasDimensionHint ? NSMakeSize(hintWidth, hintHeight) : NSZeroSize;

  NSScreen *hostScreen = [self resolveHostScreenFromPointer:hostWindowPtr];
  self.lastHostScreen = hostScreen;

  self.zoomOutButton.hidden = isVideo;
  self.zoomInButton.hidden = isVideo;
  self.zoomResetButton.hidden = isVideo;
  self.zoomOutButton.enabled = NO;
  self.zoomInButton.enabled = NO;
  self.zoomResetButton.enabled = NO;
  self.downloadButton.enabled = NO;
  self.openExternalButton.enabled = NO;

  self.scrollView.magnification = 1.0;
  self.scrollView.hidden = YES;
  self.playerView.hidden = YES;
  self.errorLabel.hidden = YES;
  [self.loadingSpinner startAnimation:nil];

  if (resizeForMedia || !self.window.isVisible) {
    NSRect targetFrame = [self targetFrameForMediaWidth:(CGFloat)hintWidth
                                                 height:(CGFloat)hintHeight
                                             hostScreen:hostScreen];
    [self applyProgrammaticFrame:targetFrame];
  }

  [self.window makeKeyAndOrderFront:nil];
  [NSApp activateIgnoringOtherApps:YES];
  return YES;
}

- (BOOL)finishPreviewWithRequestId:(uint64_t)requestId
                          filePath:(NSString *)path
                           isVideo:(BOOL)isVideo
                    resizeForMedia:(BOOL)resizeForMedia
                             owned:(BOOL)owned {
  if (!self.window || !self.window.isVisible || requestId != self.activeRequestId) {
    return NO;
  }

  NSURL *fileURL = [NSURL fileURLWithPath:path];
  self.currentFileURL = fileURL;
  self.currentFileOwned = owned;
  self.isVideo = isVideo;
  self.isLoading = NO;
  [self updateGalleryNavigationButtons];
  self.openedExternally = NO;

  [self.loadingSpinner stopAnimation:nil];
  self.errorLabel.hidden = YES;

  if (isVideo) {
    self.scrollView.hidden = YES;
    AVPlayerView *playerView = [self recreatePlayerView];
    playerView.hidden = NO;
    self.downloadButton.enabled = YES;
    self.openExternalButton.enabled = YES;

    AVURLAsset *asset = [AVURLAsset URLAssetWithURL:fileURL options:nil];
    AVPlayerItem *item = [AVPlayerItem playerItemWithAsset:asset];
    AVPlayer *player = [AVPlayer playerWithPlayerItem:item];
    playerView.player = player;
    [player play];
    [self startControlsHoverMonitoring];

    if (resizeForMedia && !self.hasDimensionHint) {
      __weak typeof(self) weakSelf = self;
      [asset loadValuesAsynchronouslyForKeys:@[ @"tracks" ]
                           completionHandler:^{
                             NSError *error = nil;
                             AVKeyValueStatus status =
                                 [asset statusOfValueForKey:@"tracks" error:&error];
                             if (status != AVKeyValueStatusLoaded) return;
                             NSArray<AVAssetTrack *> *tracks =
                                 [asset tracksWithMediaType:AVMediaTypeVideo];
                             AVAssetTrack *track = tracks.firstObject;
                             if (!track) return;
                             CGSize transformed =
                                 CGSizeApplyAffineTransform(track.naturalSize, track.preferredTransform);
                             CGFloat vw = fabs(transformed.width);
                             CGFloat vh = fabs(transformed.height);
                             if (vw < 1.0 || vh < 1.0) return;
                             dispatch_async(dispatch_get_main_queue(), ^{
                               __strong typeof(weakSelf) strongSelf = weakSelf;
                               if (!strongSelf || !strongSelf.window.isVisible ||
                                   strongSelf.activeRequestId != requestId) {
                                 return;
                               }
                               NSRect nextFrame =
                                   [strongSelf targetFrameForMediaWidth:vw
                                                                 height:vh
                                                             hostScreen:strongSelf.lastHostScreen];
                               [strongSelf applyProgrammaticFrame:nextFrame];
                             });
                           }];
    }
    return YES;
  }

  NSImage *image = [[NSImage alloc] initWithContentsOfURL:fileURL];
  if (!image) {
    [self showErrorStateWithMessage:self.loadFailedLabel];
    [self cleanupCurrentMedia];
    return NO;
  }

  NSSize actualSize = [self pixelSizeForImage:image];
  BOOL shouldResize = resizeForMedia && (
      !self.hasDimensionHint ||
      fabs(actualSize.width - self.lastHintSize.width) > 2.0 ||
      fabs(actualSize.height - self.lastHintSize.height) > 2.0);
  if (shouldResize && actualSize.width >= 1.0 && actualSize.height >= 1.0) {
    NSRect nextFrame = [self targetFrameForMediaWidth:actualSize.width
                                               height:actualSize.height
                                           hostScreen:self.lastHostScreen];
    [self applyProgrammaticFrame:nextFrame];
  }

  self.playerView.hidden = YES;
  self.scrollView.hidden = NO;
  self.zoomOutButton.enabled = YES;
  self.zoomInButton.enabled = YES;
  self.zoomResetButton.enabled = YES;
  self.downloadButton.enabled = YES;
  self.openExternalButton.enabled = YES;

  self.imageView.image = image;
  [self fitImageToViewport];
  return YES;
}

- (void)showErrorStateWithMessage:(NSString *)message {
  [self.loadingSpinner stopAnimation:nil];
  self.isLoading = NO;
  [self updateGalleryNavigationButtons];
  self.scrollView.hidden = YES;
  [self teardownPlayerView];
  self.zoomOutButton.enabled = NO;
  self.zoomInButton.enabled = NO;
  self.zoomResetButton.enabled = NO;
  self.downloadButton.enabled = NO;
  self.openExternalButton.enabled = NO;
  self.errorLabel.stringValue = message.length > 0 ? message : self.loadFailedLabel;
  self.errorLabel.hidden = NO;
}

- (void)failPreviewWithRequestId:(uint64_t)requestId message:(NSString *)message {
  if (!self.window || !self.window.isVisible || requestId != self.activeRequestId) {
    return;
  }
  [self showErrorStateWithMessage:message];
}

- (void)fitImageToViewport {
  NSImage *image = self.imageView.image;
  if (!image) return;
  self.scrollView.magnification = 1.0;
  [self.window.contentView layoutSubtreeIfNeeded];
  NSSize viewport = self.scrollView.contentView.frame.size;
  if (viewport.width < 1.0 || viewport.height < 1.0) {
    viewport = self.stageView ? self.stageView.bounds.size : self.window.contentView.bounds.size;
  }
  NSSize imageSize = [self pixelSizeForImage:image];
  if (imageSize.width < 1.0 || imageSize.height < 1.0) {
    imageSize = viewport;
  }
  CGFloat scale = MIN(viewport.width / imageSize.width, viewport.height / imageSize.height);
  if (scale > 1.0) {
    // Do not upscale tiny images past 1:1 on initial fit.
    scale = 1.0;
  }
  CGFloat fittedW = MAX(1.0, floor(imageSize.width * scale));
  CGFloat fittedH = MAX(1.0, floor(imageSize.height * scale));
  self.imageView.frame = NSMakeRect(0, 0, fittedW, fittedH);
  NSRect clipBounds = self.scrollView.contentView.bounds;
  NSRect constrained = [self.scrollView.contentView
      constrainBoundsRect:NSMakeRect(0, 0, clipBounds.size.width, clipBounds.size.height)];
  [self.scrollView.contentView scrollToPoint:constrained.origin];
  [self.scrollView reflectScrolledClipView:self.scrollView.contentView];
}

#pragma mark - Actions

- (void)handleZoomIn {
  if (self.isVideo || self.isLoading) return;
  CGFloat next = MIN(kMaxZoom, self.scrollView.magnification * kZoomStep);
  [self.scrollView.animator setMagnification:next];
}

- (void)handleZoomOut {
  if (self.isVideo || self.isLoading) return;
  CGFloat next = MAX(kMinZoom, self.scrollView.magnification / kZoomStep);
  [self.scrollView.animator setMagnification:next];
}

- (void)handleZoomReset {
  if (self.isVideo || self.isLoading) return;
  [self fitImageToViewport];
}

- (NSURL *)mediaFolderForFileURL:(NSURL *)fileURL {
  if (!fileURL) return nil;
  return [[fileURL URLByDeletingLastPathComponent] URLByStandardizingPath];
}

- (void)releaseRetainedFolder:(NSURL *)folder {
  if (!folder) return;
  [self.retainedFolders removeObject:folder];
  if ([self.retainedFolders countForObject:folder] == 0 &&
      [self.pendingCleanupFolders containsObject:folder]) {
    [self.pendingCleanupFolders removeObject:folder];
    [[NSFileManager defaultManager] removeItemAtURL:folder error:nil];
  }
}

- (BOOL)saveFileAtomicallyFromURL:(NSURL *)sourceURL
                            toURL:(NSURL *)destURL
                            error:(NSError **)errorOut {
  NSFileManager *fm = [NSFileManager defaultManager];
  NSURL *tempDir = [fm URLForDirectory:NSItemReplacementDirectory
                              inDomain:NSUserDomainMask
                     appropriateForURL:destURL
                                create:YES
                                 error:errorOut];
  if (!tempDir) {
    return NO;
  }
  NSString *tempName = destURL.lastPathComponent.length > 0 ? destURL.lastPathComponent : @"media";
  NSURL *tempFileURL = [tempDir URLByAppendingPathComponent:tempName];
  BOOL copied = [fm copyItemAtURL:sourceURL toURL:tempFileURL error:errorOut];
  if (!copied) {
    [fm removeItemAtURL:tempDir error:nil];
    return NO;
  }
  BOOL replaced = [fm replaceItemAtURL:destURL
                         withItemAtURL:tempFileURL
                        backupItemName:nil
                               options:0
                      resultingItemURL:nil
                                 error:errorOut];
  [fm removeItemAtURL:tempDir error:nil];
  return replaced;
}

- (void)presentSaveError:(NSError *)error {
  NSError *displayError =
      error ?: [NSError errorWithDomain:NSCocoaErrorDomain
                                   code:NSFileWriteUnknownError
                               userInfo:nil];
  __weak typeof(self) weakSelf = self;
  dispatch_async(dispatch_get_main_queue(), ^{
    __strong typeof(weakSelf) strongSelf = weakSelf;
    NSAlert *alert = [NSAlert alertWithError:displayError];
    if (strongSelf.window && strongSelf.window.isVisible) {
      [alert beginSheetModalForWindow:strongSelf.window completionHandler:nil];
    } else {
      [alert runModal];
    }
  });
}

- (void)handleSave {
  if (self.isLoading || !self.currentFileURL) return;
  NSURL *sourceURL = self.currentFileURL;
  NSURL *sourceFolder = self.currentFileOwned ? [self mediaFolderForFileURL:sourceURL] : nil;
  if (sourceFolder) {
    [self.retainedFolders addObject:sourceFolder];
  }
  NSSavePanel *panel = [NSSavePanel savePanel];
  panel.nameFieldStringValue = self.suggestedFilename ?: sourceURL.lastPathComponent;
  panel.canCreateDirectories = YES;
  __weak typeof(self) weakSelf = self;
  [panel beginSheetModalForWindow:self.window
                completionHandler:^(NSModalResponse result) {
                  __strong typeof(weakSelf) strongSelf = weakSelf;
                  if (!strongSelf) return;
                  if (result == NSModalResponseOK && panel.URL) {
                    NSError *error = nil;
                    if (![strongSelf saveFileAtomicallyFromURL:sourceURL
                                                         toURL:panel.URL
                                                         error:&error]) {
                      [strongSelf presentSaveError:error];
                    }
                  }
                  [strongSelf releaseRetainedFolder:sourceFolder];
                }];
}

- (void)handleOpenExternal {
  if (self.isLoading || !self.currentFileURL) return;
  self.openedExternally = YES;
  [[NSWorkspace sharedWorkspace] openURL:self.currentFileURL];
}

- (void)handleClose {
  [self.window close];
}

#pragma mark - Center Persistence (Global Cocoa Points — Extended Display Safe)

- (void)scheduleSaveCenter {
  [self.saveBoundsTimer invalidate];
  __weak typeof(self) weakSelf = self;
  self.saveBoundsTimer = [NSTimer scheduledTimerWithTimeInterval:0.25
                                                         repeats:NO
                                                           block:^(NSTimer *timer) {
                                                             [weakSelf persistCenterNow];
                                                           }];
}

- (void)persistCenterNow {
  [self.saveBoundsTimer invalidate];
  self.saveBoundsTimer = nil;
  if (!self.hasCustomCenter || self.statePath.length == 0) return;
  if (!isfinite(self.savedCenter.x) || !isfinite(self.savedCenter.y)) return;

  NSDictionary *payload = @{
    @"version" : @(kCenterStateVersion),
    @"centerX" : @(self.savedCenter.x),
    @"centerY" : @(self.savedCenter.y),
  };
  NSData *data = [NSJSONSerialization dataWithJSONObject:payload options:0 error:nil];
  if (!data) return;
  NSString *dir = [self.statePath stringByDeletingLastPathComponent];
  [[NSFileManager defaultManager] createDirectoryAtPath:dir
                            withIntermediateDirectories:YES
                                             attributes:nil
                                                  error:nil];
  [data writeToFile:self.statePath options:NSDataWritingAtomic error:nil];
}

#pragma mark - NSWindowDelegate

- (void)windowDidMove:(NSNotification *)notification {
  if (self.isProgrammaticFrameChange || !self.window || !self.window.isVisible) return;
  if (self.window.isMiniaturized || (self.window.styleMask & NSWindowStyleMaskFullScreen)) return;
  NSRect frame = self.window.frame;
  self.hasCustomCenter = YES;
  self.savedCenter = NSMakePoint(NSMidX(frame), NSMidY(frame));
  [self scheduleSaveCenter];
}

- (void)windowDidResize:(NSNotification *)notification {
  if (!self.isVideo && !self.isLoading && self.scrollView.magnification <= 1.01) {
    [self fitImageToViewport];
  }
}

- (void)windowDidResignKey:(NSNotification *)notification {
  (void)notification;
  [self cancelPendingControlsHoverFix];
}

- (void)windowWillMiniaturize:(NSNotification *)notification {
  (void)notification;
  [self cancelPendingControlsHoverFix];
}

- (void)windowWillClose:(NSNotification *)notification {
  uint64_t closingId = self.activeRequestId;
  self.activeRequestId = 0;
  self.isLoading = NO;
  [self.loadingSpinner stopAnimation:nil];
  [self persistCenterNow];
  [self cleanupCurrentMedia];
  if (self.closeCallback && closingId != 0) {
    self.closeCallback(closingId);
  }
}

- (void)cancelPendingControlsHoverFix {
  [self.controlsHoverFixTimer invalidate];
  self.controlsHoverFixTimer = nil;
}

- (void)stopControlsHoverMonitoring {
  [self cancelPendingControlsHoverFix];
  if (self.controlsHoverEventMonitor) {
    [NSEvent removeMonitor:self.controlsHoverEventMonitor];
    self.controlsHoverEventMonitor = nil;
  }
  self.lastMouseButtonPressTime = 0;
  self.lastPointerActivityTime = 0;
}

- (void)scheduleControlsHoverFixAfterDelay:(NSTimeInterval)delay {
  [self cancelPendingControlsHoverFix];
  __weak typeof(self) weakSelf = self;
  NSTimer *timer = [NSTimer scheduledTimerWithTimeInterval:delay
                                                   repeats:NO
                                                     block:^(NSTimer *t) {
                                                       (void)t;
                                                       __strong typeof(weakSelf) strongSelf = weakSelf;
                                                       if (!strongSelf) return;
                                                       strongSelf.controlsHoverFixTimer = nil;
                                                       [strongSelf reconcileStalePlayerControlsHover];
                                                     }];
  timer.tolerance = 0.15;
  self.controlsHoverFixTimer = timer;
}

- (void)startControlsHoverMonitoring {
  [self stopControlsHoverMonitoring];
  NSEventMask mask = NSEventMaskMouseMoved | NSEventMaskMouseExited |
                     NSEventMaskLeftMouseDown | NSEventMaskLeftMouseUp |
                     NSEventMaskRightMouseDown | NSEventMaskRightMouseUp |
                     NSEventMaskOtherMouseDown | NSEventMaskOtherMouseUp |
                     NSEventMaskKeyDown;
  __weak typeof(self) weakSelf = self;
  self.controlsHoverEventMonitor =
      [NSEvent addLocalMonitorForEventsMatchingMask:mask
                                            handler:^NSEvent *(NSEvent *event) {
                                              [weakSelf handleControlsHoverMonitorEvent:event];
                                              return event;
                                            }];
}

- (void)handleControlsHoverMonitorEvent:(NSEvent *)event {
  if (!self.isVideo || self.isLoading || !self.playerView || self.playerView.hidden) {
    return;
  }
  NSWindow *hostWindow = self.playerView.window;
  if (!hostWindow || !hostWindow.isVisible) {
    return;
  }

  NSEventType type = event.type;
  if (type == NSEventTypeLeftMouseDown || type == NSEventTypeRightMouseDown ||
      type == NSEventTypeOtherMouseDown) {
    if (event.window == hostWindow) {
      self.lastMouseButtonPressTime = CFAbsoluteTimeGetCurrent();
      [self cancelPendingControlsHoverFix];
    }
    return;
  }

  if (type == NSEventTypeLeftMouseUp || type == NSEventTypeRightMouseUp ||
      type == NSEventTypeOtherMouseUp) {
    if (event.window == hostWindow) {
      self.lastMouseButtonPressTime = CFAbsoluteTimeGetCurrent();
      [self scheduleControlsHoverFixAfterDelay:0.55];
    }
    return;
  }

  if (type == NSEventTypeKeyDown) {
    if (event.window == hostWindow && event.keyCode == 49) { // Spacebar play/pause toggle
      [self scheduleControlsHoverFixAfterDelay:0.4];
    }
    return;
  }

  // MouseMoved / MouseExited
  AVPlayer *player = self.playerView.player;
  if (!player || player.rate <= 0.0f) {
    return;
  }
  if (type == NSEventTypeMouseMoved && event.window != hostWindow) {
    return;
  }
  self.lastPointerActivityTime = CFAbsoluteTimeGetCurrent();
  if (!self.controlsHoverFixTimer) {
    [self scheduleControlsHoverFixAfterDelay:0.4];
  }
}

- (void)reconcileStalePlayerControlsHover {
  if (!self.isVideo || self.isLoading || !self.playerView || self.playerView.hidden) {
    return;
  }
  AVPlayer *player = self.playerView.player;
  if (!player || player.rate <= 0.0f) {
    return;
  }
  NSWindow *hostWindow = self.playerView.window;
  if (!hostWindow || !hostWindow.isVisible || !hostWindow.isKeyWindow ||
      hostWindow.attachedSheet || hostWindow.childWindows.count > 0) {
    return;
  }
  CFAbsoluteTime now = CFAbsoluteTimeGetCurrent();
  if ([NSEvent pressedMouseButtons] != 0) {
    self.lastMouseButtonPressTime = now;
    return;
  }
  if (self.lastMouseButtonPressTime > 0 && (now - self.lastMouseButtonPressTime) < 0.5) {
    // Give AVKit a brief grace window after mouse-up so scrubber retraction is never disturbed.
    [self scheduleControlsHoverFixAfterDelay:(0.55 - (now - self.lastMouseButtonPressTime))];
    return;
  }

  NSView *contentView = self.cachedPlayerContentView;
  Ivar ivar = self.cachedMouseOverControlsIvar;
  if (!contentView || !ivar || ![contentView isDescendantOf:self.playerView]) {
    ivar = NULL;
    contentView = SnackFindAVDesktopPlayerContentView(self.playerView, &ivar);
    self.cachedPlayerContentView = contentView;
    self.cachedMouseOverControlsIvar = ivar;
  }
  if (!contentView || !ivar) {
    return;
  }
  if (!SnackReadBoolIvar(contentView, ivar)) {
    return;
  }

  NSPoint screenPoint = [NSEvent mouseLocation];
  NSPoint windowPoint = [hostWindow convertPointFromScreen:screenPoint];
  NSPoint playerPoint = [self.playerView convertPoint:windowPoint fromView:nil];
  BOOL insidePlayer = NSPointInRect(playerPoint, self.playerView.bounds);
  if (insidePlayer) {
    NSView *superview = contentView.superview;
    NSPoint pointInSuper =
        superview ? [superview convertPoint:windowPoint fromView:nil] : windowPoint;
    NSView *hitView = [contentView hitTest:pointInSuper];
    if (SnackIsControlsHitView(hitView, contentView)) {
      // Pointer is currently over controls; if it was still moving right before this tick,
      // run one follow-up check in case it left controls right after.
      if (self.lastPointerActivityTime > 0 && (now - self.lastPointerActivityTime) < 0.25) {
        self.lastPointerActivityTime = 0;
        [self scheduleControlsHoverFixAfterDelay:0.4];
      }
      return;
    }
  }

  SnackWriteBoolIvar(contentView, ivar, NO);
}

- (void)teardownPlayerView {
  [self stopControlsHoverMonitoring];
  self.cachedPlayerContentView = nil;
  self.cachedMouseOverControlsIvar = NULL;
  if (self.playerView) {
    if (self.playerView.player) {
      [self.playerView.player pause];
      self.playerView.player = nil;
    }
    [self.playerView removeFromSuperview];
    self.playerView = nil;
  }
}

- (AVPlayerView *)recreatePlayerView {
  [self teardownPlayerView];
  if (!self.stageView) return nil;
  AVPlayerView *player = [[AVPlayerView alloc] initWithFrame:self.stageView.bounds];
  player.translatesAutoresizingMaskIntoConstraints = NO;
  player.controlsStyle = AVPlayerViewControlsStyleFloating;
  player.showsFullScreenToggleButton = YES;
  player.hidden = YES;
  if (self.loadingSpinner && self.loadingSpinner.superview == self.stageView) {
    [self.stageView addSubview:player positioned:NSWindowBelow relativeTo:self.loadingSpinner];
  } else {
    [self.stageView addSubview:player];
  }
  [NSLayoutConstraint activateConstraints:@[
    [player.leadingAnchor constraintEqualToAnchor:self.stageView.leadingAnchor],
    [player.trailingAnchor constraintEqualToAnchor:self.stageView.trailingAnchor],
    [player.topAnchor constraintEqualToAnchor:self.stageView.topAnchor],
    [player.bottomAnchor constraintEqualToAnchor:self.stageView.bottomAnchor],
  ]];
  self.playerView = player;
  return player;
}

- (void)dealloc {
  [_saveBoundsTimer invalidate];
  [_controlsHoverFixTimer invalidate];
  if (_controlsHoverEventMonitor) {
    [NSEvent removeMonitor:_controlsHoverEventMonitor];
  }
}

- (void)cleanupCurrentMedia {
  [self teardownPlayerView];
  self.imageView.image = nil;
  if (self.currentFileURL && self.currentFileOwned && !self.openedExternally) {
    NSURL *folder = [self mediaFolderForFileURL:self.currentFileURL];
    if (folder) {
      if ([self.retainedFolders countForObject:folder] > 0) {
        [self.pendingCleanupFolders addObject:folder];
      } else {
        [[NSFileManager defaultManager] removeItemAtURL:folder error:nil];
      }
    }
  }
  self.currentFileURL = nil;
  self.currentFileOwned = NO;
  self.suggestedFilename = nil;
  self.openedExternally = NO;
}

- (void)closeIfMatchingPath:(NSString *)path {
  if (path && self.currentFileURL && ![self.currentFileURL.path isEqualToString:path]) {
    return;
  }
  self.openedExternally = NO;
  [self.window close];
}

@end

static SnackMediaPreviewController *activeMediaController;

bool snack_begin_media_preview(uint64_t request_id,
                               const char *filename,
                               const char *state_path,
                               bool is_video,
                               uint32_t hint_width,
                               uint32_t hint_height,
                               bool resize_for_media,
                               void *host_ns_window,
                               const char *open_external_label,
                               const char *download_label,
                               const char *zoom_in_label,
                               const char *zoom_out_label,
                               const char *zoom_reset_label,
                               const char *dock_label,
                               const char *load_failed_label,
                               const char *previous_label,
                               const char *next_label,
                               uint32_t gallery_length,
                               uint32_t gallery_index,
                               bool (*dock_action)(void),
                               bool (*navigate_action)(int32_t),
                               void (*close_callback)(uint64_t)) {
  if (!state_path) return false;
  if (!activeMediaController) {
    activeMediaController = [SnackMediaPreviewController new];
  }
  NSString *nsName = filename ? [NSString stringWithUTF8String:filename] : @"";
  NSString *nsState = [NSString stringWithUTF8String:state_path];
  if (!nsState) return false;

  [activeMediaController ensureWindow];
  activeMediaController.dockButton.toolTip =
      dock_label ? [NSString stringWithUTF8String:dock_label] : @"Dock";
  activeMediaController.dockButton.accessibilityLabel = activeMediaController.dockButton.toolTip;
  activeMediaController.dockAction = dock_action;
  activeMediaController.navigateAction = navigate_action;
  activeMediaController.closeCallback = close_callback;
  [activeMediaController updateGalleryLength:gallery_length index:gallery_index];
  [activeMediaController
      applyTooltipsWithOpenExternal:open_external_label
                                        ? [NSString stringWithUTF8String:open_external_label]
                                        : @"Open with System App"
                           download:download_label ? [NSString stringWithUTF8String:download_label]
                                                   : @"Download"
                             zoomIn:zoom_in_label ? [NSString stringWithUTF8String:zoom_in_label]
                                                  : @"Zoom In"
                            zoomOut:zoom_out_label ? [NSString stringWithUTF8String:zoom_out_label]
                                                   : @"Zoom Out"
                          zoomReset:zoom_reset_label
                                        ? [NSString stringWithUTF8String:zoom_reset_label]
                                        : @"Actual Size"
                         loadFailed:load_failed_label
                                        ? [NSString stringWithUTF8String:load_failed_label]
                                        : @"Failed to load"
                           previous:previous_label ? [NSString stringWithUTF8String:previous_label]
                                                   : @"Previous"
                               next:next_label ? [NSString stringWithUTF8String:next_label]
                                               : @"Next"];
  return [activeMediaController beginPreviewWithRequestId:request_id
                                                 filename:nsName
                                                statePath:nsState
                                                  isVideo:is_video
                                                hintWidth:hint_width
                                               hintHeight:hint_height
                                            resizeForMedia:resize_for_media
                                            hostWindowPtr:host_ns_window];
}

bool snack_finish_media_preview(uint64_t request_id,
                                const char *file_path,
                                bool is_video,
                                bool resize_for_media,
                                bool owned) {
  if (!activeMediaController || !file_path) return false;
  NSString *nsPath = [NSString stringWithUTF8String:file_path];
  if (!nsPath) return false;
  return [activeMediaController finishPreviewWithRequestId:request_id
                                                  filePath:nsPath
                                                   isVideo:is_video
                                            resizeForMedia:resize_for_media
                                                     owned:owned];
}

void snack_fail_media_preview(uint64_t request_id, const char *message) {
  if (!activeMediaController) return;
  NSString *nsMsg = message ? [NSString stringWithUTF8String:message] : nil;
  [activeMediaController failPreviewWithRequestId:request_id message:nsMsg];
}

void snack_close_media_preview(const char *file_path) {
  if (!activeMediaController) return;
  NSString *nsPath = file_path ? [NSString stringWithUTF8String:file_path] : nil;
  [activeMediaController closeIfMatchingPath:nsPath];
}
