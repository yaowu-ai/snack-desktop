#import <AVFoundation/AVFoundation.h>
#import <AVKit/AVKit.h>
#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>

static const CGFloat kDefaultWindowWidth = 960.0;
static const CGFloat kDefaultWindowHeight = 720.0;
static const CGFloat kMinWindowWidth = 360.0;
static const CGFloat kMinWindowHeight = 260.0;
static const CGFloat kTitleBarProbeHeight = 48.0;
static const CGFloat kMinReachableWidth = 120.0;
static const CGFloat kMinReachableHeight = 24.0;
static const CGFloat kMinZoom = 0.25;
static const CGFloat kMaxZoom = 8.0;
static const CGFloat kZoomStep = 1.25;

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
@end

@protocol SnackMediaKeyHandler <NSObject>
- (void)handleZoomIn;
- (void)handleZoomOut;
- (void)handleZoomReset;
- (void)handleSave;
- (void)handleClose;
@end

@interface SnackMediaPreviewWindow : NSWindow
@property(nonatomic, weak) id<SnackMediaKeyHandler> keyHandler;
@end

@implementation SnackMediaPreviewWindow
- (void)cancelOperation:(id)sender {
  [self.keyHandler handleClose];
}

- (BOOL)performKeyEquivalent:(NSEvent *)event {
  if (event.type != NSEventTypeKeyDown) return [super performKeyEquivalent:event];
  NSEventModifierFlags mods = event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
  NSString *chars = event.charactersIgnoringModifiers.lowercaseString;
  if (mods == NSEventModifierFlagCommand) {
    if ([chars isEqualToString:@"w"]) {
      [self.keyHandler handleClose];
      return YES;
    }
    if ([chars isEqualToString:@"="] || [chars isEqualToString:@"+"]) {
      [self.keyHandler handleZoomIn];
      return YES;
    }
    if ([chars isEqualToString:@"-"]) {
      [self.keyHandler handleZoomOut];
      return YES;
    }
    if ([chars isEqualToString:@"0"]) {
      [self.keyHandler handleZoomReset];
      return YES;
    }
    if ([chars isEqualToString:@"s"]) {
      [self.keyHandler handleSave];
      return YES;
    }
  }
  if (event.keyCode == 53) { // Escape
    [self.keyHandler handleClose];
    return YES;
  }
  return [super performKeyEquivalent:event];
}
@end

@interface SnackMediaPreviewController : NSObject <NSWindowDelegate, SnackMediaKeyHandler>
@property(nonatomic, strong) SnackMediaPreviewWindow *window;
@property(nonatomic, strong) SnackImageScrollView *scrollView;
@property(nonatomic, strong) NSImageView *imageView;
@property(nonatomic, strong) AVPlayerView *playerView;
@property(nonatomic, strong) NSVisualEffectView *toolbarPill;
@property(nonatomic, strong) NSStackView *toolbarStack;
@property(nonatomic, strong) NSButton *zoomOutButton;
@property(nonatomic, strong) NSButton *zoomInButton;
@property(nonatomic, strong) NSButton *zoomResetButton;
@property(nonatomic, strong) NSButton *dockButton;
@property(nonatomic, assign) bool (*dockAction)(void);
@property(nonatomic, strong) NSButton *downloadButton;
@property(nonatomic, strong) NSButton *openExternalButton;
@property(nonatomic, strong) NSURL *currentFileURL;
@property(nonatomic, copy) NSString *suggestedFilename;
@property(nonatomic, copy) NSString *statePath;
@property(nonatomic, assign) BOOL isVideo;
@property(nonatomic, assign) BOOL openedExternally;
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
  }
  return self;
}

- (void)ensureWindow {
  if (self.window) return;

  NSWindowStyleMask style = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                            NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable |
                            NSWindowStyleMaskFullSizeContentView;
  NSRect initialRect = NSMakeRect(0, 0, kDefaultWindowWidth, kDefaultWindowHeight);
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

  // Image scroll view
  SnackImageScrollView *scroll = [[SnackImageScrollView alloc] initWithFrame:content.bounds];
  scroll.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
  scroll.drawsBackground = NO;
  scroll.hasHorizontalScroller = YES;
  scroll.hasVerticalScroller = YES;
  scroll.autohidesScrollers = YES;
  scroll.allowsMagnification = YES;
  scroll.minMagnification = kMinZoom;
  scroll.maxMagnification = kMaxZoom;

  SnackCenteredClipView *clip = [[SnackCenteredClipView alloc] initWithFrame:content.bounds];
  clip.drawsBackground = NO;
  scroll.contentView = clip;

  NSImageView *imgView = [[NSImageView alloc] initWithFrame:content.bounds];
  imgView.imageScaling = NSImageScaleProportionallyUpOrDown;
  imgView.animates = YES;
  scroll.documentView = imgView;

  __weak typeof(self) weakSelf = self;
  scroll.onDoubleClick = ^{
    __strong typeof(weakSelf) strongSelf = weakSelf;
    if (!strongSelf || strongSelf.isVideo) return;
    if (strongSelf.scrollView.magnification > 1.05) {
      [strongSelf handleZoomReset];
    } else {
      [strongSelf.scrollView.animator setMagnification:2.0];
    }
  };

  [content addSubview:scroll];
  self.scrollView = scroll;
  self.imageView = imgView;

  // Video player view
  AVPlayerView *player = [[AVPlayerView alloc] initWithFrame:content.bounds];
  player.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
  player.controlsStyle = AVPlayerViewControlsStyleFloating;
  player.showsFullScreenToggleButton = YES;
  player.hidden = YES;
  [content addSubview:player];
  self.playerView = player;

  // Minimal floating native toolbar (top-right, no filename, no header text)
  NSVisualEffectView *pill = [[NSVisualEffectView alloc] initWithFrame:NSZeroRect];
  pill.translatesAutoresizingMaskIntoConstraints = NO;
  pill.material = NSVisualEffectMaterialHUDWindow;
  pill.blendingMode = NSVisualEffectBlendingModeWithinWindow;
  pill.state = NSVisualEffectStateActive;
  pill.wantsLayer = YES;
  pill.layer.cornerRadius = 16.0;
  pill.layer.masksToBounds = YES;
  pill.layer.borderWidth = 0.5;
  pill.layer.borderColor = [[NSColor colorWithWhite:1.0 alpha:0.16] CGColor];

  self.zoomOutButton = [self makeToolbarButtonWithSymbol:@"minus.magnifyingglass"
                                                fallback:@"-"
                                                  action:@selector(handleZoomOut)];
  self.zoomInButton = [self makeToolbarButtonWithSymbol:@"plus.magnifyingglass"
                                               fallback:@"+"
                                                 action:@selector(handleZoomIn)];
  self.zoomResetButton = [self makeToolbarButtonWithSymbol:@"1.magnifyingglass"
                                                  fallback:@"1:1"
                                                    action:@selector(handleZoomReset)];
  self.dockButton = [self makeToolbarButtonWithSymbol:@"sidebar.right" fallback:@"◧" action:@selector(handleDock)];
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
    self.downloadButton,
    self.openExternalButton,
    self.dockButton,
  ]];
  stack.translatesAutoresizingMaskIntoConstraints = NO;
  stack.orientation = NSUserInterfaceLayoutOrientationHorizontal;
  stack.spacing = 4.0;
  stack.edgeInsets = NSEdgeInsetsMake(2.0, 8.0, 2.0, 8.0);
  [pill addSubview:stack];
  [content addSubview:pill];

  [NSLayoutConstraint activateConstraints:@[
    [stack.leadingAnchor constraintEqualToAnchor:pill.leadingAnchor],
    [stack.trailingAnchor constraintEqualToAnchor:pill.trailingAnchor],
    [stack.topAnchor constraintEqualToAnchor:pill.topAnchor],
    [stack.bottomAnchor constraintEqualToAnchor:pill.bottomAnchor],
    [pill.heightAnchor constraintEqualToConstant:32.0],
    [pill.trailingAnchor constraintEqualToAnchor:content.trailingAnchor constant:-12.0],
    [pill.topAnchor constraintEqualToAnchor:content.topAnchor constant:10.0],
  ]];

  self.toolbarPill = pill;
  self.toolbarStack = stack;
}

- (NSButton *)makeToolbarButtonWithSymbol:(NSString *)symbolName
                                 fallback:(NSString *)fallback
                                   action:(SEL)action {
  NSButton *button = [[NSButton alloc] initWithFrame:NSZeroRect];
  button.translatesAutoresizingMaskIntoConstraints = NO;
  button.bordered = NO;
  button.bezelStyle = NSBezelStyleRecessed;
  button.target = self;
  button.action = action;
  button.contentTintColor = [NSColor colorWithWhite:0.95 alpha:1.0];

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
  return button;
}

- (void)handleDock {
  if (self.dockAction && self.dockAction()) [self.window close];
}

- (void)applyTooltipsWithOpenExternal:(NSString *)openExternal
                             download:(NSString *)download
                               zoomIn:(NSString *)zoomIn
                              zoomOut:(NSString *)zoomOut
                            zoomReset:(NSString *)zoomReset {
  self.openExternalButton.toolTip = openExternal;
  self.downloadButton.toolTip = download;
  self.zoomInButton.toolTip = zoomIn;
  self.zoomOutButton.toolTip = zoomOut;
  self.zoomResetButton.toolTip = zoomReset;
}

- (BOOL)openFileAtPath:(NSString *)path
              filename:(NSString *)filename
             statePath:(NSString *)statePath
               isVideo:(BOOL)isVideo {
  [self ensureWindow];
  [self cleanupCurrentMedia];

  NSURL *fileURL = [NSURL fileURLWithPath:path];
  self.currentFileURL = fileURL;
  self.suggestedFilename = filename.length > 0 ? filename : fileURL.lastPathComponent;
  self.statePath = statePath;
  self.isVideo = isVideo;
  self.openedExternally = NO;

  BOOL wasVisible = self.window.isVisible;
  if (!wasVisible) {
    [self restoreWindowFrame];
  }

  self.zoomOutButton.hidden = isVideo;
  self.zoomInButton.hidden = isVideo;
  self.zoomResetButton.hidden = isVideo;

  if (isVideo) {
    self.scrollView.hidden = YES;
    self.playerView.hidden = NO;
    AVPlayer *player = [AVPlayer playerWithURL:fileURL];
    self.playerView.player = player;
    [player play];
  } else {
    self.playerView.hidden = YES;
    self.scrollView.hidden = NO;
    NSImage *image = [[NSImage alloc] initWithContentsOfURL:fileURL];
    if (!image) {
      [self cleanupCurrentMedia];
      return NO;
    }
    self.imageView.image = image;
    [self fitImageToViewport];
  }

  [self.window makeKeyAndOrderFront:nil];
  [NSApp activateIgnoringOtherApps:YES];
  return YES;
}

- (void)fitImageToViewport {
  NSImage *image = self.imageView.image;
  if (!image) return;
  NSSize viewport = self.scrollView.contentView.bounds.size;
  if (viewport.width < 1.0 || viewport.height < 1.0) {
    viewport = self.window.contentView.bounds.size;
  }
  NSSize imageSize = image.size;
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
  self.scrollView.magnification = 1.0;
  self.imageView.frame = NSMakeRect(0, 0, fittedW, fittedH);
  [self.scrollView.contentView scrollToPoint:NSZeroPoint];
  [self.scrollView reflectScrolledClipView:self.scrollView.contentView];
}

#pragma mark - Actions

- (void)handleZoomIn {
  if (self.isVideo) return;
  CGFloat next = MIN(kMaxZoom, self.scrollView.magnification * kZoomStep);
  [self.scrollView.animator setMagnification:next];
}

- (void)handleZoomOut {
  if (self.isVideo) return;
  CGFloat next = MAX(kMinZoom, self.scrollView.magnification / kZoomStep);
  [self.scrollView.animator setMagnification:next];
}

- (void)handleZoomReset {
  if (self.isVideo) return;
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
  if (!self.currentFileURL) return;
  NSURL *sourceURL = self.currentFileURL;
  NSURL *sourceFolder = [self mediaFolderForFileURL:sourceURL];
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
  if (!self.currentFileURL) return;
  self.openedExternally = YES;
  [[NSWorkspace sharedWorkspace] openURL:self.currentFileURL];
}

- (void)handleClose {
  [self.window close];
}

#pragma mark - Window State Persistence (Global Cocoa Points — Extended Display Safe)

- (BOOL)rectHasReachableTitleBar:(NSRect)rect onScreen:(NSScreen *)screen {
  NSRect visible = screen.visibleFrame;
  CGFloat barHeight = MIN(kTitleBarProbeHeight, rect.size.height);
  NSRect titleBar =
      NSMakeRect(rect.origin.x, NSMaxY(rect) - barHeight, rect.size.width, barHeight);
  NSRect intersection = NSIntersectionRect(titleBar, visible);
  return intersection.size.width >= kMinReachableWidth &&
         intersection.size.height >= kMinReachableHeight;
}

- (NSRect)clampRect:(NSRect)rect toScreen:(NSScreen *)screen {
  NSRect visible = screen.visibleFrame;
  if (rect.size.width > visible.size.width) {
    rect.size.width = visible.size.width;
    rect.origin.x = visible.origin.x;
  }
  if (rect.size.height > visible.size.height) {
    rect.size.height = visible.size.height;
    rect.origin.y = visible.origin.y;
  }
  return rect;
}

- (NSRect)defaultCenteredRect {
  NSScreen *target = [NSApp mainWindow].screen ?: [NSScreen mainScreen];
  if (!target) {
    return NSMakeRect(100, 100, kDefaultWindowWidth, kDefaultWindowHeight);
  }
  NSRect visible = target.visibleFrame;
  CGFloat w = MIN(kDefaultWindowWidth, visible.size.width);
  CGFloat h = MIN(kDefaultWindowHeight, visible.size.height);
  CGFloat x = floor(visible.origin.x + (visible.size.width - w) * 0.5);
  CGFloat y = floor(visible.origin.y + (visible.size.height - h) * 0.5);
  return NSMakeRect(x, y, w, h);
}

- (void)restoreWindowFrame {
  NSRect targetFrame = [self defaultCenteredRect];
  if (self.statePath.length > 0) {
    NSData *data = [NSData dataWithContentsOfFile:self.statePath];
    if (data) {
      id parsed = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
      if ([parsed isKindOfClass:[NSDictionary class]]) {
        NSDictionary *dict = (NSDictionary *)parsed;
        NSNumber *x = dict[@"x"];
        NSNumber *y = dict[@"y"];
        NSNumber *w = dict[@"width"];
        NSNumber *h = dict[@"height"];
        if ([x isKindOfClass:[NSNumber class]] && [y isKindOfClass:[NSNumber class]] &&
            [w isKindOfClass:[NSNumber class]] && [h isKindOfClass:[NSNumber class]]) {
          NSRect saved = NSMakeRect(x.doubleValue, y.doubleValue, w.doubleValue, h.doubleValue);
          if (saved.size.width >= kMinWindowWidth && saved.size.height >= kMinWindowHeight &&
              saved.size.width <= 32768.0 && saved.size.height <= 32768.0) {
            NSScreen *matched = nil;
            for (NSScreen *screen in [NSScreen screens]) {
              if ([self rectHasReachableTitleBar:saved onScreen:screen]) {
                matched = screen;
                break;
              }
            }
            if (matched) {
              targetFrame = [self clampRect:saved toScreen:matched];
            } else {
              // Saved monitor was disconnected: preserve size (clamped) and center on primary/main screen.
              NSScreen *fallback = [NSApp mainWindow].screen ?: [NSScreen mainScreen];
              if (fallback) {
                NSRect visible = fallback.visibleFrame;
                CGFloat cw = MIN(saved.size.width, visible.size.width);
                CGFloat ch = MIN(saved.size.height, visible.size.height);
                targetFrame = NSMakeRect(
                    floor(visible.origin.x + (visible.size.width - cw) * 0.5),
                    floor(visible.origin.y + (visible.size.height - ch) * 0.5), cw, ch);
              }
            }
          }
        }
      }
    }
  }
  [self.window setFrame:targetFrame display:YES];
}

- (void)scheduleSaveBounds {
  [self.saveBoundsTimer invalidate];
  __weak typeof(self) weakSelf = self;
  self.saveBoundsTimer = [NSTimer scheduledTimerWithTimeInterval:0.25
                                                         repeats:NO
                                                           block:^(NSTimer *timer) {
                                                             [weakSelf persistBoundsNow];
                                                           }];
}

- (void)persistBoundsNow {
  [self.saveBoundsTimer invalidate];
  self.saveBoundsTimer = nil;
  if (!self.window || self.statePath.length == 0) return;
  if (self.window.isMiniaturized || (self.window.styleMask & NSWindowStyleMaskFullScreen)) return;
  NSRect frame = self.window.frame;
  if (frame.size.width < kMinWindowWidth || frame.size.height < kMinWindowHeight) return;

  NSDictionary *payload = @{
    @"version" : @1,
    @"x" : @(frame.origin.x),
    @"y" : @(frame.origin.y),
    @"width" : @(frame.size.width),
    @"height" : @(frame.size.height),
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
  [self scheduleSaveBounds];
}

- (void)windowDidResize:(NSNotification *)notification {
  [self scheduleSaveBounds];
  if (!self.isVideo && self.scrollView.magnification <= 1.01) {
    [self fitImageToViewport];
  }
}

- (void)windowWillClose:(NSNotification *)notification {
  [self persistBoundsNow];
  [self cleanupCurrentMedia];
}

- (void)cleanupCurrentMedia {
  if (self.playerView.player) {
    [self.playerView.player pause];
    self.playerView.player = nil;
  }
  self.imageView.image = nil;
  if (self.currentFileURL && !self.openedExternally) {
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

bool snack_open_media_preview(const char *file_path,
                              const char *filename,
                              const char *state_path,
                              bool is_video,
                              const char *open_external_label,
                              const char *download_label,
                              const char *zoom_in_label,
                              const char *zoom_out_label,
                              const char *zoom_reset_label,
                              const char *dock_label,
                              bool (*dock_action)(void)) {
  if (!file_path || !state_path) return false;
  if (!activeMediaController) {
    activeMediaController = [SnackMediaPreviewController new];
  }
  NSString *nsPath = [NSString stringWithUTF8String:file_path];
  NSString *nsName = filename ? [NSString stringWithUTF8String:filename] : @"";
  NSString *nsState = [NSString stringWithUTF8String:state_path];
  if (!nsPath || !nsState) return false;

  [activeMediaController ensureWindow];
  activeMediaController.dockButton.toolTip = [NSString stringWithUTF8String:dock_label];
  activeMediaController.dockButton.accessibilityLabel = activeMediaController.dockButton.toolTip;
  activeMediaController.dockAction = dock_action;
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
                                        : @"Actual Size"];
  return [activeMediaController openFileAtPath:nsPath
                                      filename:nsName
                                     statePath:nsState
                                       isVideo:is_video];
}

void snack_close_media_preview(const char *file_path) {
  if (!activeMediaController) return;
  NSString *nsPath = file_path ? [NSString stringWithUTF8String:file_path] : nil;
  [activeMediaController closeIfMatchingPath:nsPath];
}
