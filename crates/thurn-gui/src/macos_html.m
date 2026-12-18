#import <AppKit/AppKit.h>
#import <WebKit/WebKit.h>

// GDK translates events for its own NSWindows before AppKit can dispatch
// them to subviews. A borderless child keeps native selection and scrolling
// inside the reader while GTK owns the parent and all application shortcuts.
typedef bool (*Event)(void *, const char *, const char *, const char *, double, double);
typedef void (*Result)(void *, const char *);
typedef struct {
    const char *css; // NULL for Original
    float red, green, blue;
} ThurnStyle;

static double wheelLines;
void thurn_html_wheel_lines(double lines) { wheelLines = lines; }
void thurn_html_scroll(void *handle, double lines);

@interface ThurnReader : NSWindow <WKNavigationDelegate, WKScriptMessageHandler>
@property(nonatomic) void *context;
@property(nonatomic) Event event;
@property(nonatomic) WKWebView *web;
@property(nonatomic) NSTextField *loading;
@property(nonatomic) NSImageView *cover;
@property(nonatomic) BOOL capturing;
@property(nonatomic) BOOL prepared;
@property(nonatomic) NSColor *displayedColor;
@property(nonatomic) NSColor *pageColor;
@property(nonatomic) WKNavigation *navigation;
@property(nonatomic, copy) NSString *page;
@property(nonatomic, copy) NSString *css;
@property(nonatomic, copy) NSString *loadingCSS;
@property(nonatomic, copy) NSString *query;
@property(nonatomic) BOOL ready;
@property(nonatomic) BOOL retried;
@property(nonatomic) BOOL configured;
@property(nonatomic) BOOL rulesFailed;
@end

// This runs in WebKit's isolated client world. The message itself cannot run
// scripts. Never open a link or offer WebKit's default Open/Download menu.
static NSString *const events =
    @"const send=(kind,a,e)=>window.webkit.messageHandlers.thurn.postMessage("
     "[kind,a?.href||'',a?.innerText||'',e.clientX,e.clientY]);"
     "for(const type of ['click','auxclick','contextmenu','dragstart','mouseover','mouseout'])"
     "document.addEventListener(type,e=>{"
     "const a=e.target.closest?.('a[href]');"
     "if(type==='mouseover'||type==='mouseout'){"
       "if(a)send('hover',type==='mouseover'?a:null,e);return;}"
     "e.preventDefault();"
     "if(type==='contextmenu'){"
       "const selected=!window.getSelection().isCollapsed;"
       "if(selected||!a)return send(selected?'selection':'menu',null,e);}"
     "if(a && type!=='dragstart' && !(type==='auxclick' && e.button===2))send('link',a,e);"
     "},true);";

@implementation ThurnReader
- (void)sendEvent:(NSEvent *)event {
    if (!_ready) return;
    if (event.type == NSEventTypeScrollWheel && !event.hasPreciseScrollingDeltas &&
        wheelLines > 0 && event.scrollingDeltaY != 0) {
        thurn_html_scroll((__bridge void *)self, -event.scrollingDeltaY * wheelLines);
        return;
    }
    if (event.type == NSEventTypeLeftMouseDown || event.type == NSEventTypeRightMouseDown) {
        [self.parentWindow makeKeyWindow];
        if (_context) _event(_context, "focus", "", "", 0, 0);
    }
    [super sendEvent:event];
}

- (void)userContentController:(WKUserContentController *)controller
      didReceiveScriptMessage:(WKScriptMessage *)message {
    if (!_context || !_ready || !self.parentWindow || !message.frameInfo.mainFrame) return;
    NSArray *args = message.body;
    if (![args isKindOfClass:NSArray.class] || args.count != 5) return;
    double z = self.web.pageZoom;
    _event(_context, [args[0] UTF8String], [args[1] UTF8String], [args[2] UTF8String],
           [args[3] doubleValue] * z, [args[4] doubleValue] * z);
}

- (void)webView:(WKWebView *)web decidePolicyForNavigationAction:(WKNavigationAction *)action
        decisionHandler:(void (^)(WKNavigationActionPolicy))decide {
    BOOL local = action.targetFrame.mainFrame && action.navigationType == WKNavigationTypeOther &&
                 [action.request.URL.absoluteString isEqual:@"about:blank"];
    decide(local ? WKNavigationActionPolicyAllow : WKNavigationActionPolicyCancel);
}

- (void)fail {
    _ready = NO;
    _prepared = NO;
    if (_context) _event(_context, "failed", "", "", 0, 0);
}

- (void)holdPage {
    // WebKit can still report the previous canvas at didFinishNavigation,
    // so remember the resolved Original color before changing documents.
    if (@available(macOS 12.0, *)) {
        if (_ready && !_css) _displayedColor = _web.underPageBackgroundColor;
    }
    _ready = NO;
    _prepared = NO;
}

- (void)clearCover {
    [_cover removeFromSuperview];
    _cover = nil;
}

- (void)showLoading {
    [self holdPage];
    [self clearCover];
    _web.hidden = YES;
    NSColor *color = _displayedColor ?: _pageColor;
    self.backgroundColor = color;
    NSColor *rgb = [color colorUsingColorSpace:NSColorSpace.sRGBColorSpace];
    CGFloat brightness = 0.299 * rgb.redComponent + 0.587 * rgb.greenComponent + 0.114 * rgb.blueComponent;
    _loading.textColor = brightness > 0.5 ? NSColor.darkGrayColor : NSColor.whiteColor;
    _loading.hidden = NO;
}

- (void)start {
    if (!_page || !_context || _capturing) return;
    if (_rulesFailed) {
        [self fail];
        return;
    }
    if (!_configured) return;
    if (@available(macOS 12.0, *)) _web.underPageBackgroundColor = _css ? _pageColor : nil;
    _loadingCSS = _css;
    NSString *html = _page;
    if (_loadingCSS) {
        // for_clean supplies a fixed head with a CSP and a base stylesheet.
        // Give WebKit the palette before its first layout, after both of those.
        NSString *css = [_loadingCSS stringByReplacingOccurrencesOfString:@"<" withString:@"\\3c "];
        NSString *style = [NSString stringWithFormat:@"<style data-thurn>%@</style>", css];
        NSRange head = [html rangeOfString:@"</head>"];
        html = [html stringByReplacingCharactersInRange:NSMakeRange(head.location == NSNotFound ? 0 : head.location, 0)
                                             withString:style];
    }
    _navigation = [_web loadHTMLString:html baseURL:nil];
}

// Keep a single WKWebView. Freeze only its visible viewport while reusing
// it for the next message. Rapid selections share the same snapshot.
- (void)capturePage {
    _capturing = YES;
    [_web takeSnapshotWithConfiguration:nil completionHandler:^(NSImage *image, __unused NSError *error) {
        self.capturing = NO;
        if (!self.context || !self.page) return;
        if (image && self.parentWindow && self.loading.hidden) {
            self.cover = [NSImageView imageViewWithImage:image];
            self.cover.frame = self.contentView.bounds;
            self.cover.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
            [self.contentView addSubview:self.cover];
        }
        [self start];
    }];
}

- (void)setReaderStyle:(ThurnStyle)style {
    _css = style.css ? @(style.css) : nil;
    _pageColor = _css ? [NSColor colorWithSRGBRed:style.red green:style.green blue:style.blue alpha:1]
                      : NSColor.whiteColor;
    if (_ready) {
        if (@available(macOS 12.0, *)) _web.underPageBackgroundColor = _pageColor;
        _displayedColor = _pageColor;
        self.backgroundColor = _displayedColor;
    }
}

- (void)applyStyle {
    if (!_css || !_ready) return;
    [_web callAsyncJavaScript:@"let style=document.head.querySelector('style[data-thurn]');"
          "if(!style){style=document.createElement('style');style.dataset.thurn='';document.head.append(style);}"
          "style.textContent=css;"
        arguments:@{@"css": _css} inFrame:nil inContentWorld:WKContentWorld.defaultClientWorld
        completionHandler:nil];
}

- (void)webView:(WKWebView *)web didFinishNavigation:(WKNavigation *)navigation {
    if (navigation != _navigation || !_context) return;
    // Navigation can finish before the new document paints. Request one
    // point after the pending screen updates, including for a hidden reader.
    WKSnapshotConfiguration *config = [WKSnapshotConfiguration new];
    config.rect = NSMakeRect(0, 0, 1, 1);
    config.afterScreenUpdates = YES;
    [web takeSnapshotWithConfiguration:config completionHandler:^(NSImage *image, NSError *error) {
        if (navigation != self.navigation || !self.context) return;
        if (error || !image) {
            [self fail];
            return;
        }
        // The palette may have changed while WebKit was rendering.
        if (self.css && ![self.css isEqualToString:self.loadingCSS]) {
            [self start];
            return;
        }
        self.prepared = self.event(self.context, "ready", "", "", 0, 0);
        if (!self.prepared) self.page = nil;
    }];
}

- (void)presentPage {
    if (!_prepared) return;
    _prepared = NO;
    [self clearCover];
    _displayedColor = _pageColor;
    self.backgroundColor = _displayedColor;
    _ready = YES;
    _loading.hidden = YES;
    _web.hidden = NO;
}

- (void)webView:(WKWebView *)web didFailNavigation:(WKNavigation *)navigation withError:(NSError *)error {
    if (navigation == _navigation) [self fail];
}

- (void)webView:(WKWebView *)web didFailProvisionalNavigation:(WKNavigation *)navigation withError:(NSError *)error {
    if (navigation == _navigation) [self fail];
}

- (void)webViewWebContentProcessDidTerminate:(WKWebView *)web {
    if (!_page) return;
    if (_retried) { [self fail]; return; }
    _retried = YES;
    _ready = NO;
    _prepared = NO;
    [self start];
}

- (void)configure {
    WKWebViewConfiguration *config = [WKWebViewConfiguration new];
    config.websiteDataStore = WKWebsiteDataStore.nonPersistentDataStore;
    config.defaultWebpagePreferences.allowsContentJavaScript = NO;
    config.preferences.javaScriptCanOpenWindowsAutomatically = NO;
    config.mediaTypesRequiringUserActionForPlayback = WKAudiovisualMediaTypeAll;
    WKContentWorld *world = WKContentWorld.defaultClientWorld;
    [config.userContentController addScriptMessageHandler:self contentWorld:world name:@"thurn"];
    [config.userContentController addUserScript:[[WKUserScript alloc] initWithSource:events
        injectionTime:WKUserScriptInjectionTimeAtDocumentStart forMainFrameOnly:YES inContentWorld:world]];
    _web = [[WKWebView alloc] initWithFrame:self.contentView.bounds configuration:config];
    _web.navigationDelegate = self;
    _web.allowsLinkPreview = NO;
    _web.hidden = YES;
    _web.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    [self.contentView addSubview:_web];
    _loading = [NSTextField labelWithString:@"Loading message…"];
    _loading.hidden = YES;
    _loading.translatesAutoresizingMaskIntoConstraints = NO;
    [self.contentView addSubview:_loading];
    [NSLayoutConstraint activateConstraints:@[
        [_loading.centerXAnchor constraintEqualToAnchor:self.contentView.centerXAnchor],
        [_loading.centerYAnchor constraintEqualToAnchor:self.contentView.centerYAnchor]
    ]];

    // A second network block in addition to thurn-render's sanitizer and CSP.
    // Compile just the fixed rule, never a URL or data from a message.
    __weak ThurnReader *weak = self;
    [WKContentRuleListStore.defaultStore compileContentRuleListForIdentifier:@"ThurnOffline"
        encodedContentRuleList:@"[{\"trigger\":{\"url-filter\":\".*\"},\"action\":{\"type\":\"block\"}},"
            "{\"trigger\":{\"url-filter\":\"^data:\"},\"action\":{\"type\":\"ignore-previous-rules\"}},"
            "{\"trigger\":{\"url-filter\":\"^about:blank$\"},\"action\":{\"type\":\"ignore-previous-rules\"}}]"
        completionHandler:^(WKContentRuleList *rules, NSError *error) {
            ThurnReader *reader = weak;
            if (!reader.context) return;
            if (!rules) {
                NSLog(@"Thurn offline rules failed: %@", error);
                reader.rulesFailed = YES;
                [reader fail];
                return;
            }
            [reader.web.configuration.userContentController addContentRuleList:rules];
            reader.configured = YES;
            [reader start];
        }];
}
@end

void *thurn_html_new(void *context, Event event) {
    ThurnReader *reader = [[ThurnReader alloc] initWithContentRect:NSMakeRect(0,0,320,200)
        styleMask:NSWindowStyleMaskBorderless backing:NSBackingStoreBuffered defer:YES];
    reader.releasedWhenClosed = NO;
    reader.hasShadow = NO;
    reader.excludedFromWindowsMenu = YES;
    reader.animationBehavior = NSWindowAnimationBehaviorNone;
    reader.collectionBehavior = NSWindowCollectionBehaviorFullScreenAuxiliary |
                                NSWindowCollectionBehaviorIgnoresCycle;
    reader.context = context;
    reader.event = event;
    return (__bridge_retained void *)reader;
}

void thurn_html_position(void *handle, NSWindow *parent, double x, double y, double width, double height) {
    ThurnReader *reader = (__bridge ThurnReader *)handle;
    if (reader.parentWindow != parent) {
        [reader.parentWindow removeChildWindow:reader];
        [reader orderOut:nil];
    }
    if (!parent) {
        [reader clearCover];
        return;
    }
    // Mapping a previously hidden HTML pane can run inside the ready
    // callback, before GTK has painted the replacement headers.
    if (!reader.parentWindow && !reader.ready && !reader.prepared && reader.loading.hidden) return;
    NSView *view = parent.contentView;
    if (!view.flipped) y = NSHeight(view.bounds) - y - height;
    NSRect rect = [view convertRect:NSMakeRect(x,y,width,height) toView:nil];
    rect = NSIntegralRect([parent convertRectToScreen:rect]);
    if (!NSEqualRects(reader.frame, rect)) [reader setFrame:rect display:YES];
    if (!reader.parentWindow) {
        // AppKit inserts the child immediately above its owner. Never raise
        // it on page completion: another window or popup may already be open.
        [parent addChildWindow:reader ordered:NSWindowAbove];
    }
    [reader presentPage];
}

void thurn_html_drop(void *handle) {
    ThurnReader *reader = (__bridge_transfer ThurnReader *)handle;
    reader.context = NULL;
    reader.web.navigationDelegate = nil;
    [reader.web.configuration.userContentController
        removeScriptMessageHandlerForName:@"thurn" contentWorld:WKContentWorld.defaultClientWorld];
    [reader.web stopLoading];
    [reader.parentWindow removeChildWindow:reader];
    [reader close];
}

bool thurn_html_loading(void *handle) {
    ThurnReader *reader = (__bridge ThurnReader *)handle;
    if (!reader.web || !reader.parentWindow || !reader.visible) return false;
    reader.navigation = nil;
    reader.page = nil;
    reader.query = nil;
    [reader showLoading];
    [reader.web stopLoading];
    return true;
}

void thurn_html_load(void *handle, const char *page, ThurnStyle style, double zoom) {
    ThurnReader *reader = (__bridge ThurnReader *)handle;
    reader.navigation = nil;
    BOOL capture = reader.ready && reader.parentWindow && reader.visible;
    [reader holdPage];
    reader.retried = NO;
    reader.query = nil;
    reader.page = @(page);
    if (!reader.web) [reader configure];
    [reader setReaderStyle:style];
    reader.web.pageZoom = zoom;
    if (capture) [reader capturePage];
    else [reader start];
}

void thurn_html_style(void *handle, ThurnStyle style) {
    ThurnReader *reader = (__bridge ThurnReader *)handle;
    if (!reader.css) return;
    [reader setReaderStyle:style];
    [reader applyStyle];
}

void thurn_html_zoom(void *handle, double zoom) {
    [(__bridge ThurnReader *)handle web].pageZoom = zoom;
}

void thurn_html_scroll(void *handle, double lines) {
    WKWebView *web = [(__bridge ThurnReader *)handle web];
    [web callAsyncJavaScript:@"const s=getComputedStyle(document.body);"
        "window.scrollBy(0,n*(parseFloat(s.lineHeight)||parseFloat(s.fontSize)*1.3));"
        arguments:@{@"n": @(lines)} inFrame:nil inContentWorld:WKContentWorld.defaultClientWorld completionHandler:nil];
}

void thurn_html_select_all(void *handle) {
    WKWebView *web = [(__bridge ThurnReader *)handle web];
    [web evaluateJavaScript:@"window.getSelection().selectAllChildren(document.body)"
        inFrame:nil inContentWorld:WKContentWorld.defaultClientWorld completionHandler:nil];
}

void thurn_html_selection(void *handle, void *context, Result result) {
    ThurnReader *reader = (__bridge ThurnReader *)handle;
    if (!reader.ready) { result(context, ""); return; }
    WKWebView *web = reader.web;
    [web evaluateJavaScript:@"window.getSelection().toString()" inFrame:nil
        inContentWorld:WKContentWorld.defaultClientWorld completionHandler:^(id text, __unused NSError *error) {
            result(context, [text UTF8String] ?: "");
        }];
}

// GTK's development screenshot only captures its own widget tree. Capture
// this view separately, without reading any other windows or the screen.
void thurn_html_snapshot(void *handle, void *context, Result result) {
    ThurnReader *reader = (__bridge ThurnReader *)handle;
    if (!reader.ready || !reader.parentWindow) { result(context, ""); return; }
    [reader.web takeSnapshotWithConfiguration:nil completionHandler:^(NSImage *image, __unused NSError *error) {
        if (!image) { result(context, ""); return; }
        NSBitmapImageRep *bitmap = [NSBitmapImageRep imageRepWithData:image.TIFFRepresentation];
        NSData *png = [bitmap representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
        result(context, [png base64EncodedStringWithOptions:0].UTF8String ?: "");
    }];
}

void thurn_html_find_again(void *handle, bool forward) {
    ThurnReader *reader = (__bridge ThurnReader *)handle;
    if (!reader.query.length) return;
    WKFindConfiguration *options = [WKFindConfiguration new];
    options.backwards = !forward;
    options.wraps = YES;
    [reader.web findString:reader.query withConfiguration:options completionHandler:^(__unused WKFindResult *r) {}];
}

void thurn_html_find(void *handle, const char *text, void *context, Result result) {
    ThurnReader *reader = (__bridge ThurnReader *)handle;
    reader.query = @(text);
    if (!reader.web || !reader.query.length) {
        [reader.web findString:@"" withConfiguration:nil completionHandler:^(__unused WKFindResult *r) {}];
        result(context, "0");
        return;
    }
    [reader.web callAsyncJavaScript:@"return document.body.innerText.toLowerCase().split(q.toLowerCase()).length-1;"
        arguments:@{@"q": reader.query} inFrame:nil inContentWorld:WKContentWorld.defaultClientWorld
        completionHandler:^(id count, __unused NSError *error) {
            result(context, [[count stringValue] UTF8String] ?: "0");
        }];
    thurn_html_find_again(handle, true);
}
