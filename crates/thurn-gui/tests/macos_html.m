// Run on a Mac with a graphical session from the project root.
// clang -fobjc-arc -framework WebKit -framework AppKit crates/thurn-gui/tests/macos_html.m -o
// target/test-html && target/test-html
#import "../src/macos_html.m"
#include <netinet/in.h>
#include <poll.h>
#include <sys/socket.h>

static int links, failures, completions, selectionMenus;
static bool acceptPage = true;
static NSString *response;
static bool event(void *ctx, const char *kind, const char *href, const char *label, double x, double y) {
    printf("event %s %s %s\n", kind, href, label);
    if (!strcmp(kind, "ready")) {
        completions++;
        return acceptPage;
    }
    if (!strcmp(kind, "link")) {
        assert(!strcmp(href, "https://example.invalid/"));
        assert(!strcmp(label, "Link label"));
        links++;
    }
    if (!strcmp(kind, "selection")) selectionMenus++;
    if (!strcmp(kind, "failed"))
        failures++;
    return true;
}
static void result(void *ctx, const char *value) { response = @(value); }
static void waitUntil(BOOL (^ready)(void)) {
    NSDate *end = [NSDate dateWithTimeIntervalSinceNow:10];
    while (!ready() && [end timeIntervalSinceNow] > 0) {
        [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.025]];
    }
    assert(ready());
}
static void paintPage(ThurnReader *reader) {
    waitUntil(^BOOL { return reader.prepared || failures; });
    assert(reader.prepared && !reader.ready);
    thurn_html_position((__bridge void *)reader, reader.parentWindow, 15, 30,
                        NSWidth(reader.frame), NSHeight(reader.frame));
    assert(reader.ready && !reader.cover && reader.loading.hidden && !reader.web.hidden);
}
static id evaluate(ThurnReader *reader, NSString *code) {
    __block id result;
    __block bool complete = NO;
    [reader.web evaluateJavaScript:code
                           inFrame:nil
                    inContentWorld:WKContentWorld.defaultClientWorld
                 completionHandler:^(id value, NSError *error) {
                     if (error)
                         NSLog(@"Error %@", error);
                     result = value;
                     complete = YES;
                 }];
    waitUntil(^BOOL {
        return complete;
    });
    return result;
}
int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        [NSApp finishLaunching];
        NSWindow *parent = [[NSWindow alloc] initWithContentRect:NSMakeRect(200, 200, 650, 450)
                                                       styleMask:NSWindowStyleMaskTitled
                                                         backing:NSBackingStoreBuffered
                                                           defer:NO];
        parent.title = @"Thurn reader test";
        [parent orderFront:nil];
        void *handle = thurn_html_new((void *)1, event);
        ThurnReader *reader = (__bridge ThurnReader *)handle;
        thurn_html_position(handle, parent, 15, 30, 600, 350);
        // A real, local-only listener would receive a connection if WebKit
        // attempted to load the tracking image. Exercise the native block even
        // without the sanitizer and CSP present in actual messages.
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        struct sockaddr_in local = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
        socklen_t size = sizeof(local);
        assert(bind(fd, (struct sockaddr *)&local, size) == 0);
        assert(getsockname(fd, (struct sockaddr *)&local, &size) == 0);
        assert(listen(fd, 1) == 0);
        NSString *html = [NSString
            stringWithFormat:@"<body><script>document.body.id='ran'</script><h1>HTML test</h1><a "
                             @"href='https://example.invalid/'>Link label</a><p>test</p><img "
                             @"src='http://127.0.0.1:%d/tracking'>"
                              "<img "
                              "src='data:image/"
                              "png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+"
                              "A8AAQUBAScY42YAAAAASUVORK5CYII='></body>",
                             ntohs(local.sin_port)];
        ThurnStyle dark = {"html,body{background:rgb(18, 19, 20);color:white}", 18/255.f, 19/255.f, 20/255.f};
        thurn_html_load(handle, html.UTF8String, dark, 1.);
        paintPage(reader);
        assert(reader.ready && reader.visible);
        struct pollfd pending = {.fd = fd, .events = POLLIN};
        assert(poll(&pending, 1, 0) == 0);
        close(fd);
        assert([evaluate(reader, @"document.images[1].naturalWidth") intValue] == 1);
        assert([evaluate(reader, @"document.body.id") isEqual:@""]);
        assert([evaluate(reader, @"getComputedStyle(document.body).backgroundColor")
            isEqual:@"rgb(18, 19, 20)"]);
        thurn_html_find(handle, "test", NULL, result);
        waitUntil(^BOOL {
            return response != nil;
        });
        assert([response isEqual:@"2"]);
        response = nil;
        thurn_html_select_all(handle);
        thurn_html_selection(handle, NULL, result);
        waitUntil(^BOOL {
            return response != nil;
        });
        assert([response containsString:@"Link label"]);
        evaluate(reader, @"document.querySelector('a').dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))");
        waitUntil(^BOOL { return selectionMenus == 1; });
        assert(links == 0);
        ThurnStyle changed = {"body{background:rgb(90, 80, 70)}", 90/255.f, 80/255.f, 70/255.f};
        thurn_html_style(handle, changed);
        assert([evaluate(reader, @"getComputedStyle(document.body).backgroundColor")
            isEqual:@"rgb(90, 80, 70)"]);
        evaluate(reader, @"document.querySelector('a').click();true");
        waitUntil(^BOOL {
            return links == 1;
        });
        assert([reader.web.URL.absoluteString isEqual:@"about:blank"]);
        thurn_html_position(handle, NULL, 0, 0, 0, 0);
        assert(!reader.visible);
        thurn_html_position(handle, parent, 15, 30, 300, 275);
        thurn_html_load(handle, "<body style='background:#abcdef'>Original</body>", (ThurnStyle){0}, 1.2);
        paintPage(reader);
        assert([evaluate(reader, @"getComputedStyle(document.body).backgroundColor")
            isEqual:@"rgb(171, 205, 239)"]);
        assert(reader.visible && NSWidth(reader.web.frame) == 300);
        assert([evaluate(reader, @"document.body.innerText") isEqual:@"Original"]);
        // A skipped local message must never replace the displayed page,
        // even when it finishes before the next selection reaches WebKit.
        int before = completions;
        acceptPage = false;
        thurn_html_load(handle, "<body>Skipped</body>", dark, 1.2);
        assert(reader.loading.hidden && !reader.web.hidden);
        waitUntil(^BOOL { return completions > before; });
        assert(!reader.ready && !reader.prepared && reader.cover.image && reader.loading.hidden);
        NSImageView *cover = reader.cover;
        acceptPage = true;
        thurn_html_load(handle, "<body>Next</body>", dark, 1.2);
        waitUntil(^BOOL { return reader.prepared; });
        assert(reader.cover == cover && reader.loading.hidden);
        // A cache miss still replaces the snapshot with the last displayed
        // canvas color, even if a newer document is ready under the cover.
        assert(thurn_html_loading(handle));
        assert(reader.visible && reader.web.hidden && !reader.loading.hidden);
        if (@available(macOS 12.0, *)) {
            assert(fabs(reader.backgroundColor.redComponent - 171/255.) < 0.01);
        }
        assert(thurn_html_loading(handle));
        for (int i = 0; i < 5; i++) {
            NSColor *previous = reader.backgroundColor;
            thurn_html_load(handle, "<body>White page</body>", (ThurnStyle){0}, 1.);
            assert([reader.backgroundColor isEqual:previous] && !reader.loading.hidden);
            paintPage(reader);
            assert(reader.loading.hidden && !reader.web.hidden);
            // WebKit reports the resolved canvas after the new view paints.
            if (@available(macOS 12.0, *)) {
                waitUntil(^BOOL { return reader.web.underPageBackgroundColor.redComponent > 0.99; });
            }
            assert(thurn_html_loading(handle));
            NSColor *bg = [reader.backgroundColor colorUsingColorSpace:NSColorSpace.sRGBColorSpace];
            assert(bg.redComponent > 0.99 && bg.greenComponent > 0.99 && bg.blueComponent > 0.99);
            assert(!reader.loading.hidden && reader.web.hidden);
        }
        // Capture the initial style before didFinishNavigation can change it.
        WKUserScript *probe = [[WKUserScript alloc]
            initWithSource:@"window.initialColor = getComputedStyle(document.body).backgroundColor"
            injectionTime:WKUserScriptInjectionTimeAtDocumentEnd
            forMainFrameOnly:YES inContentWorld:WKContentWorld.defaultClientWorld];
        [reader.web.configuration.userContentController addUserScript:probe];
        for (int i = 0; i < 6; i++) {
            NSString *page = [NSString stringWithFormat:@"<!DOCTYPE html><html><head><style>body{background:white}</style></head><body>Mail %d</body></html>", i];
            thurn_html_load(handle, page.UTF8String, dark, 1.);
            assert(i == 0 ? (reader.web.hidden && !reader.loading.hidden)
                          : (!reader.web.hidden && reader.loading.hidden));
            assert(i == 0 ? reader.backgroundColor.redComponent > 0.99 : reader.backgroundColor.redComponent < 0.1);
            if (@available(macOS 12.0, *)) {
                assert(reader.web.underPageBackgroundColor.redComponent < 0.1);
            }
            waitUntil(^BOOL { return reader.prepared; });
            if (i > 0) assert(reader.cover.image && reader.loading.hidden);
            paintPage(reader);
            assert(!reader.web.hidden);
            assert([evaluate(reader, @"window.initialColor") isEqual:@"rgb(18, 19, 20)"]);
        }
        thurn_html_load(handle, "<html><head></head><body>Previous</body></html>", changed, 1.);
        thurn_html_load(handle, "<html><head></head><body>Latest</body></html>", changed, 1.);
        thurn_html_style(handle, dark);
        paintPage(reader);
        assert([evaluate(reader, @"document.body.innerText") isEqual:@"Latest"]);
        assert([evaluate(reader, @"window.initialColor") isEqual:@"rgb(18, 19, 20)"]);
        assert(failures == 0);
        thurn_html_drop(handle);
        assert(!reader.parentWindow && !reader.visible);
        puts("Native WKWebView tests passed");
    }
}
