#import <Foundation/Foundation.h>
#import <WebKit/WebKit.h>
#import <objc/runtime.h>

typedef void (*SnackNavigationFailedCallback)(NSInteger error_code, void *context);
typedef void (*SnackProcessTerminatedCallback)(void *context);

static const void *kSnackNavProxyKey = &kSnackNavProxyKey;

@interface SnackWKNavigationDelegateProxy : NSObject <WKNavigationDelegate>
@property (nonatomic, weak) id<WKNavigationDelegate> originalDelegate;
@property (nonatomic, assign) SnackNavigationFailedCallback onFailed;
@property (nonatomic, assign) SnackProcessTerminatedCallback onTerminated;
@property (nonatomic, assign) void *context;
@end

@implementation SnackWKNavigationDelegateProxy

- (BOOL)respondsToSelector:(SEL)aSelector {
    if (aSelector == @selector(webView:didFailProvisionalNavigation:withError:)
        || aSelector == @selector(webView:didFailNavigation:withError:)
        || aSelector == @selector(webViewWebContentProcessDidTerminate:)) {
        return YES;
    }
    id<WKNavigationDelegate> orig = self.originalDelegate;
    return [orig respondsToSelector:aSelector] || [super respondsToSelector:aSelector];
}

- (id)forwardingTargetForSelector:(SEL)aSelector {
    id<WKNavigationDelegate> orig = self.originalDelegate;
    if ([orig respondsToSelector:aSelector]) {
        return orig;
    }
    return [super forwardingTargetForSelector:aSelector];
}

- (void)webView:(WKWebView *)webView
didFailProvisionalNavigation:(WKNavigation *)navigation
      withError:(NSError *)error {
    if (error && error.code != NSURLErrorCancelled && self.onFailed) {
        self.onFailed(error.code, self.context);
    }
    id<WKNavigationDelegate> orig = self.originalDelegate;
    if ([orig respondsToSelector:@selector(webView:didFailProvisionalNavigation:withError:)]) {
        [orig webView:webView didFailProvisionalNavigation:navigation withError:error];
    }
}

- (void)webView:(WKWebView *)webView
didFailNavigation:(WKNavigation *)navigation
      withError:(NSError *)error {
    if (error && error.code != NSURLErrorCancelled && self.onFailed) {
        self.onFailed(error.code, self.context);
    }
    id<WKNavigationDelegate> orig = self.originalDelegate;
    if ([orig respondsToSelector:@selector(webView:didFailNavigation:withError:)]) {
        [orig webView:webView didFailNavigation:navigation withError:error];
    }
}

- (void)webViewWebContentProcessDidTerminate:(WKWebView *)webView {
    if (self.onTerminated) {
        self.onTerminated(self.context);
    }
    id<WKNavigationDelegate> orig = self.originalDelegate;
    if ([orig respondsToSelector:@selector(webViewWebContentProcessDidTerminate:)]) {
        [orig webViewWebContentProcessDidTerminate:webView];
    }
}

@end

void snack_install_macos_webview_recovery(
    void *wk_webview_ptr,
    SnackNavigationFailedCallback on_failed,
    SnackProcessTerminatedCallback on_terminated,
    void *context
) {
    if (!wk_webview_ptr) {
        return;
    }
    @try {
        WKWebView *webView = (__bridge WKWebView *)wk_webview_ptr;
        if (![webView isKindOfClass:[WKWebView class]]) {
            return;
        }
        id<WKNavigationDelegate> existing = webView.navigationDelegate;
        if ([existing isKindOfClass:[SnackWKNavigationDelegateProxy class]]) {
            SnackWKNavigationDelegateProxy *proxy = (SnackWKNavigationDelegateProxy *)existing;
            proxy.onFailed = on_failed;
            proxy.onTerminated = on_terminated;
            proxy.context = context;
            return;
        }

        SnackWKNavigationDelegateProxy *proxy = [[SnackWKNavigationDelegateProxy alloc] init];
        proxy.originalDelegate = existing;
        proxy.onFailed = on_failed;
        proxy.onTerminated = on_terminated;
        proxy.context = context;

        // Retain the proxy for the lifetime of the WKWebView (navigationDelegate is weak).
        objc_setAssociatedObject(webView, kSnackNavProxyKey, proxy, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
        webView.navigationDelegate = proxy;
    } @catch (NSException *exception) {
        (void)exception;
    }
}
