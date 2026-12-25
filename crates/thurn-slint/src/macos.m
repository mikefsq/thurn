#import <AppKit/AppKit.h>
#import <Network/Network.h>
#import <PDFKit/PDFKit.h>
#import <UserNotifications/UserNotifications.h>
#import <objc/runtime.h>

static NSMenu *dockMenu;
static void (*showMenu)(NSApplication *, SEL, NSMenu *);
static NSEvent *routeKey(NSEvent *event);
static void setMainMenu(NSApplication *app, SEL command, NSMenu *menu);
static NSStatusItem *statusItem;

// winit requires its own delegate object, so add the missing methods to its class.
static void (*openItem)(const char *);
static void (*reopenApp)(void);
static void (*quitApp)(void);

static void openURLs(id self, SEL _cmd, NSApplication *app, NSArray<NSURL *> *urls) {
    for (NSURL *url in urls) openItem((url.isFileURL ? url.path : url.absoluteString).UTF8String);
}

static BOOL reopen(id self, SEL _cmd, NSApplication *app, BOOL visible) {
    reopenApp();
    return NO;
}

static NSApplicationTerminateReply terminate(id self, SEL _cmd, NSApplication *app) {
    quitApp();
    return NSTerminateCancel;
}

static NSMenu *applicationDockMenu(id self, SEL _cmd, NSApplication *app) {
    return dockMenu;
}

// Cmd.menu-key marks Slint popup shortcuts. Let AppKit lay out the key column
// before it measures the menu. Leave ordinary titles and existing shortcuts alone.
static void menuKey(NSMenuItem *item) {
    if (item.keyEquivalent.length) return;
    NSString *title = item.title;
    NSRange split = [title rangeOfString:@"\u2063    " options:NSLiteralSearch];
    if (split.location == NSNotFound) return;
    NSString *hint = [title substringFromIndex:NSMaxRange(split)];
    NSEventModifierFlags flags = 0;
    NSUInteger i = 0;
    for (; i < hint.length; i++) {
        unichar c = [hint characterAtIndex:i];
        if (c == u'⌘') flags |= NSEventModifierFlagCommand;
        else if (c == u'⇧') flags |= NSEventModifierFlagShift;
        else if (c == u'⌥') flags |= NSEventModifierFlagOption;
        else break;
    }
    NSString *key = [hint substringFromIndex:i];
    if (key.length == 1) key = key.lowercaseString;
    else if ([key isEqual:@"Return"]) key = @"\r";
    else {
        unichar code;
        if ([key isEqual:@"LeftArrow"]) code = NSLeftArrowFunctionKey;
        else if ([key isEqual:@"RightArrow"]) code = NSRightArrowFunctionKey;
        else if ([key isEqual:@"UpArrow"]) code = NSUpArrowFunctionKey;
        else if ([key isEqual:@"DownArrow"]) code = NSDownArrowFunctionKey;
        else if ([key isEqual:@"Delete"]) code = NSDeleteFunctionKey;
        else if ([key isEqual:@"F2"]) code = NSF2FunctionKey;
        else if ([key isEqual:@"F5"]) code = NSF5FunctionKey;
        else return;
        key = [NSString stringWithCharacters:&code length:1];
    }
    item.title = [title substringToIndex:split.location];
    item.keyEquivalent = key;
    item.keyEquivalentModifierMask = flags;
}

// Call after winit set its delegate and before the event loop runs.
void thurn_app_init(void (*open)(const char *), void (*activate)(void), void (*quit)(void)) {
    id<NSApplicationDelegate> delegate = NSApp.delegate;
    if (!delegate) return;
    openItem = open;
    reopenApp = activate;
    quitApp = quit;
    Class class = [delegate class];
    class_addMethod(class, @selector(application:openURLs:), (IMP)openURLs, "v@:@@");
    class_addMethod(class, @selector(applicationShouldHandleReopen:hasVisibleWindows:), (IMP)reopen, "c@:@c");
    class_addMethod(class, @selector(applicationShouldTerminate:), (IMP)terminate, "Q@:@");
    class_addMethod(class, @selector(applicationDockMenu:), (IMP)applicationDockMenu, "@@:@");
    Method show = class_getInstanceMethod([NSApp class], @selector(setMainMenu:));
    showMenu = (void (*)(NSApplication *, SEL, NSMenu *))method_setImplementation(show, (IMP)setMainMenu);
    [NSNotificationCenter.defaultCenter addObserverForName:NSMenuDidAddItemNotification object:nil queue:nil usingBlock:^(NSNotification *note) {
        NSMenu *menu = note.object;
        menuKey([menu itemAtIndex:[note.userInfo[@"NSMenuItemIndex"] integerValue]]);
    }];
    [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown handler:^(NSEvent *event) { return routeKey(event); }];
    // AppKit asks a delegate for its methods only when it is set.
    NSApp.delegate = nil;
    NSApp.delegate = delegate;
}

void thurn_watch_network(void (*changed)(bool)) {
    static nw_path_monitor_t monitor;
    if (monitor) return;
    monitor = nw_path_monitor_create();
    nw_path_monitor_set_queue(monitor, dispatch_get_main_queue());
    nw_path_monitor_set_update_handler(monitor, ^(nw_path_t path) {
        changed(nw_path_get_status(path) != nw_path_status_unsatisfied);
    });
    nw_path_monitor_start(monitor);
}

int32_t thurn_screen_width(void) {
    return (int32_t)NSScreen.mainScreen.frame.size.width;
}

static const UNAuthorizationOptions notificationOptions =
    UNAuthorizationOptionAlert | UNAuthorizationOptionBadge;

// AppKit updates and the permission callback both use the main queue.
static int64_t unreadCount = -1;
static BOOL badgeRequested;
static BOOL badgeEnabled = YES; // Unbundled binaries use AppKit directly.

static void displayBadge(void) {
    NSDockTile *tile = NSApp.dockTile;
    tile.badgeLabel = badgeEnabled && unreadCount > 0 ? @(unreadCount).stringValue : nil;
    [tile display];
}

static void refreshBadgePermission(void) {
    [UNUserNotificationCenter.currentNotificationCenter
        getNotificationSettingsWithCompletionHandler:^(UNNotificationSettings *settings) {
            dispatch_async(dispatch_get_main_queue(), ^{
                badgeEnabled = settings.badgeSetting == UNNotificationSettingEnabled;
                // Mail and the App icon preference may have changed while waiting.
                displayBadge();
            });
        }];
}

@interface ThurnNotifications : NSObject <UNUserNotificationCenterDelegate>
@property(nonatomic) void (*openMessage)(int64_t);
@end

@implementation ThurnNotifications
- (void)userNotificationCenter:(UNUserNotificationCenter *)center
    didReceiveNotificationResponse:(UNNotificationResponse *)response
             withCompletionHandler:(void (^)(void))done {
    NSNumber *message = response.notification.request.content.userInfo[@"message"];
    if (message && [response.actionIdentifier isEqual:UNNotificationDefaultActionIdentifier]) {
        dispatch_async(dispatch_get_main_queue(), ^{
            self.openMessage(message.longLongValue);
        });
    }
    done();
}

- (void)userNotificationCenter:(UNUserNotificationCenter *)center
       willPresentNotification:(UNNotification *)notification
         withCompletionHandler:(void (^)(UNNotificationPresentationOptions))done {
    if (@available(macOS 11.0, *)) {
        done(UNNotificationPresentationOptionBanner | UNNotificationPresentationOptionList);
    } else {
        done(UNNotificationPresentationOptionNone);
    }
}
@end

// The notification center holds a weak reference to its delegate.
static ThurnNotifications *delegate;

void thurn_notifications_init(void (*openMessage)(int64_t)) {
    // UNUserNotificationCenter requires an application bundle.
    if (![NSBundle.mainBundle.bundleIdentifier hasPrefix:@"dev.thurn.Mail"]) return;
    delegate = [ThurnNotifications new];
    delegate.openMessage = openMessage;
    UNUserNotificationCenter.currentNotificationCenter.delegate = delegate;
    // Reapply the count when returning from macOS Notification settings.
    [NSNotificationCenter.defaultCenter addObserverForName:NSApplicationDidBecomeActiveNotification
        object:nil queue:NSOperationQueue.mainQueue usingBlock:^(__unused NSNotification *note) {
            if (badgeRequested) refreshBadgePermission();
        }];
}

void thurn_badge(int64_t count) {
    if (unreadCount == count) return;
    unreadCount = count;
    // Ask once on the first unread message, even if new-mail alerts are off.
    // Demo windows and unbundled binaries don't use Notification Center.
    if (delegate && count > 0 && !badgeRequested) {
        badgeRequested = YES;
        badgeEnabled = NO;
        [UNUserNotificationCenter.currentNotificationCenter
            requestAuthorizationWithOptions:notificationOptions
            completionHandler:^(BOOL granted, NSError *error) {
                if (error) NSLog(@"Thurn badge authorization failed: %@", error);
                if (granted) refreshBadgePermission();
            }];
    } else {
        displayBadge();
    }
}

void thurn_notify(const char *key, const char *title, const char *body, int64_t message) {
    if (!delegate) return;
    UNMutableNotificationContent *content = [UNMutableNotificationContent new];
    content.title = @(title);
    content.body = @(body);
    if (message) content.userInfo = @{@"message": @(message)};
    UNNotificationRequest *request = [UNNotificationRequest requestWithIdentifier:@(key)
                                                                         content:content
                                                                         trigger:nil];
    UNUserNotificationCenter *center = UNUserNotificationCenter.currentNotificationCenter;
    [center requestAuthorizationWithOptions:notificationOptions
                         completionHandler:^(BOOL granted, NSError *error) {
        if (error) NSLog(@"Thurn notification authorization failed: %@", error);
        if (granted) [center addNotificationRequest:request withCompletionHandler:nil];
    }];
}

// The Dock can deliver an action without the original NSMenuItem as sender.
// Give each item a target holding its stable ID, retained by representedObject.
@interface ThurnMenuAction : NSObject
@property(nonatomic) int32_t identifier;
@property(nonatomic) void (*selectItem)(int32_t);
@property(nonatomic) BOOL foreground;
@end

@implementation ThurnMenuAction
- (void)perform:(id)sender {
    if (self.foreground) {
        if (@available(macOS 14.0, *)) {
            [NSApp activate];
        } else {
            [NSApp activateIgnoringOtherApps:YES];
        }
    }
    self.selectItem(self.identifier);
}
@end

// A single-color version of the stamp's post horn. AppKit tints template
// images for the menu bar background and selected state.
static NSImage *postHorn(void) {
    NSImage *image = [NSImage imageWithSize:NSMakeSize(20, 18) flipped:NO
        drawingHandler:^BOOL(__unused NSRect rect) {
            NSAffineTransform *tilt = [NSAffineTransform transform];
            [tilt translateXBy:10 yBy:9];
            [tilt rotateByDegrees:12];
            [tilt translateXBy:-10 yBy:-9];
            [tilt concat];
            [NSColor.blackColor set];
            NSBezierPath *horn = [NSBezierPath bezierPathWithOvalInRect:NSMakeRect(4, 3, 7, 7)];
            horn.lineWidth = 2;
            horn.lineCapStyle = NSLineCapStyleRound;
            [horn moveToPoint:NSMakePoint(1.5, 10)];
            [horn lineToPoint:NSMakePoint(12, 10)];
            [horn moveToPoint:NSMakePoint(1.5, 9)];
            [horn lineToPoint:NSMakePoint(1.5, 11)];
            [horn stroke];
            NSBezierPath *bell = [NSBezierPath bezierPath];
            [bell moveToPoint:NSMakePoint(9, 10)];
            [bell lineToPoint:NSMakePoint(16, 14.5)];
            [bell lineToPoint:NSMakePoint(16, 5.5)];
            [bell closePath];
            [bell fill];
            NSRectFill(NSMakeRect(17.5, 6.5, 1.5, 7));
            return YES;
        }];
    image.template = YES;
    image.accessibilityDescription = @"Thurn";
    return image;
}

// Matches system/macos.rs. All pointers except the callback are borrowed for
// this call only. Parents appear before their children.
typedef struct {
    int32_t identifier, parent;
    const char *label;
    bool submenu, disabled, foreground;
} ThurnMenuItem;

void thurn_menus_update(const ThurnMenuItem *items, size_t count, bool status,
                        int64_t unread, void (*selectItem)(int32_t)) {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Thurn"];
    menu.autoenablesItems = NO;
    NSMutableDictionary *parents = [@{@0: menu} mutableCopy];
    for (size_t i = 0; i < count; i++) {
        const ThurnMenuItem *entry = &items[i];
        NSMenu *parent = parents[@(entry->parent)];
        if (!entry->label) {
            [parent addItem:NSMenuItem.separatorItem];
            continue;
        }
        NSString *title = @(entry->label);
        NSMenuItem *item = [parent addItemWithTitle:title action:NULL keyEquivalent:@""];
        if (entry->submenu) {
            item.submenu = [[NSMenu alloc] initWithTitle:title];
            item.submenu.autoenablesItems = NO;
            parents[@(entry->identifier)] = item.submenu;
        } else if (entry->disabled) {
            item.enabled = NO;
        } else {
            ThurnMenuAction *action = [ThurnMenuAction new];
            action.identifier = entry->identifier;
            action.selectItem = selectItem;
            action.foreground = entry->foreground;
            item.representedObject = action;
            item.target = action;
            item.action = @selector(perform:);
        }
    }
    dockMenu = menu;
    NSStatusBar *bar = NSStatusBar.systemStatusBar;
    if (!status) {
        if (statusItem) [bar removeStatusItem:statusItem];
        statusItem = nil;
        return;
    }
    if (!statusItem) {
        statusItem = [bar statusItemWithLength:NSVariableStatusItemLength];
        statusItem.button.image = postHorn();
        statusItem.button.imagePosition = NSImageLeading;
        statusItem.button.toolTip = @"Thurn";
    }
    statusItem.button.title = unread > 0 ? @(unread).stringValue : @"";
    // The Dock supplies its own Quit. Use the same termination checks here.
    NSMenu *statusMenu = [menu copy];
    [statusMenu addItem:NSMenuItem.separatorItem];
    [statusMenu addItemWithTitle:@"Quit Thurn" action:@selector(terminate:) keyEquivalent:@""].target = NSApp;
    statusItem.menu = statusMenu;
}

void thurn_menus_remove(void) {
    if (statusItem) [NSStatusBar.systemStatusBar removeStatusItem:statusItem];
    statusItem = nil;
    dockMenu = nil;
}

void thurn_paper(double *width, double *height) {
    NSSize size = NSPrintInfo.sharedPrintInfo.paperSize;
    *width = MIN(size.width, size.height);
    *height = MAX(size.width, size.height);
}

bool thurn_print(const char *path) {
    PDFDocument *pdf = [[PDFDocument alloc] initWithURL:[NSURL fileURLWithPath:@(path)]];
    NSWindow *window = NSApp.keyWindow ?: NSApp.mainWindow;
    if (!pdf || !window) return false;
    NSPrintInfo *info = [NSPrintInfo.sharedPrintInfo copy];
    info.orientation = NSPaperOrientationPortrait;
    NSPrintOperation *operation = [pdf printOperationForPrintInfo:info scalingMode:kPDFPrintPageScaleDownToFit autoRotate:NO];
    // A sheet returns at once. A modal loop would stop winit inside its own callback.
    [operation runOperationModalForWindow:window delegate:nil didRunSelector:NULL contextInfo:NULL];
    return true;
}

@interface ThurnDrag : NSObject <NSDraggingSource>
@end

@implementation ThurnDrag
- (NSDragOperation)draggingSession:(NSDraggingSession *)session
    sourceOperationMaskForDraggingContext:(NSDraggingContext)context {
    return context == NSDraggingContextOutsideApplication ? NSDragOperationCopy : NSDragOperationNone;
}

// AppKit keeps the mouse button release of a drag. winit still waits for it.
- (void)draggingSession:(NSDraggingSession *)session endedAtPoint:(NSPoint)point operation:(NSDragOperation)operation {
    NSWindow *window = NSApp.keyWindow;
    if (!window) return;
    NSEvent *up = [NSEvent mouseEventWithType:NSEventTypeLeftMouseUp location:[window convertPointFromScreen:point]
        modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:window.windowNumber
        context:nil eventNumber:0 clickCount:1 pressure:0];
    [NSApp postEvent:up atStart:NO];
}
@end

static NSMenu *mainMenu;
static BOOL menuLent; // The front window borrows the menu of the main window.

// Slint gives a window without a MenuBar one with only the app item. The main menu must stay.
static void setMainMenu(NSApplication *app, SEL command, NSMenu *menu) {
    if (menu.numberOfItems == 1 && mainMenu.numberOfItems > 1) return;
    mainMenu = menu;
    showMenu(app, command, menu);
}

// Command keys belong to the front window. The menu bar would take them first.
static NSEvent *routeKey(NSEvent *event) {
    if (!(event.modifierFlags & NSEventModifierFlagCommand)) return event;
    NSWindow *window = NSApp.keyWindow;
    if (!window) return event;
    NSString *key = event.charactersIgnoringModifiers.lowercaseString;
    BOOL ours = [window.contentView isKindOfClass:NSClassFromString(@"WinitView")];
    if (!ours) {
        // Text fields of system dialogs. The Edit menu acts on the main window.
        BOOL shift = (event.modifierFlags & NSEventModifierFlagShift) != 0;
        SEL edit = [key isEqual:@"x"] ? @selector(cut:) : [key isEqual:@"c"] ? @selector(copy:)
            : [key isEqual:@"v"] ? @selector(paste:) : [key isEqual:@"a"] ? @selector(selectAll:)
            : [key isEqual:@"z"] ? (shift ? NSSelectorFromString(@"redo:") : NSSelectorFromString(@"undo:")) : NULL;
        return edit && [NSApp sendAction:edit to:nil from:nil] ? nil : event;
    }
    // Quit, Hide, Minimize, next window and Settings work everywhere.
    if (!menuLent || !key.length || [@"qhm`," containsString:key]) return event;
    [window sendEvent:event];
    return nil;
}

// Call after each focus change.
void thurn_keep_menu(bool main) { menuLent = !main && mainMenu.numberOfItems > 1; }

// A popup menu takes all mouse events, so poll. Over another title this menu closes and `next` opens that one.
void thurn_track_titles(const float *edges, size_t count, float top, float bottom, int32_t open, void (*next)(int32_t)) {
    NSWindow *window = NSApp.keyWindow;
    if (!window) return;
    NSData *copy = [NSData dataWithBytes:edges length:count * sizeof *edges];
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    __block NSTimer *timer;
    __block id begin, end;
    void (^stop)(void) = ^{
        [timer invalidate];
        if (begin) [center removeObserver:begin];
        if (end) [center removeObserver:end];
        begin = end = nil;
    };
    begin = [center addObserverForName:NSMenuDidBeginTrackingNotification object:nil queue:nil usingBlock:^(NSNotification *note) {
        if (timer) return;
        NSMenu *menu = note.object;
        timer = [NSTimer timerWithTimeInterval:0.03 repeats:YES block:^(__unused NSTimer *tick) {
            NSPoint screen = NSEvent.mouseLocation;
            // The menu can lie over the titles near the lower screen edge.
            if ([NSWindow windowNumberAtPoint:screen belowWindowWithWindowNumber:0] != window.windowNumber) return;
            NSPoint at = [window.contentView convertPoint:[window convertPointFromScreen:screen] fromView:nil];
            if (at.y < top || at.y >= bottom) return;
            const float *x = copy.bytes;
            for (size_t i = 0; i + 1 < count; i++) {
                if (at.x < x[i] || at.x >= x[i + 1] || (int32_t)i == open) continue;
                stop();
                [menu cancelTrackingWithoutAnimation];
                next((int32_t)i);
                return;
            }
        }];
        [NSRunLoop.mainRunLoop addTimer:timer forMode:NSRunLoopCommonModes];
    }];
    end = [center addObserverForName:NSMenuDidEndTrackingNotification object:nil queue:nil usingBlock:^(__unused NSNotification *note) { stop(); }];
    // The menu opens before the queue runs again. An empty one never does.
    dispatch_async(dispatch_get_main_queue(), ^{ if (!timer) stop(); });
}

void thurn_set_parent(void *view, void *parent) {
    NSWindow *child = ((__bridge NSView *)view).window;
    NSWindow *owner = ((__bridge NSView *)parent).window;
    if (!child || child.parentWindow == owner) return;
    [child.parentWindow removeChildWindow:child];
    [owner addChildWindow:child ordered:NSWindowAbove];
    if (owner) [child makeKeyWindow];
}

// False when the button is up again.
bool thurn_drag_files(const char *const *paths, size_t count) {
    static ThurnDrag *source;
    if (!source) source = [ThurnDrag new];
    NSWindow *window = NSApp.keyWindow;
    if (!window || !(NSEvent.pressedMouseButtons & 1)) return false;
    NSPoint at = window.mouseLocationOutsideOfEventStream;
    NSMutableArray *items = [NSMutableArray new];
    for (size_t i = 0; i < count; i++) {
        NSURL *url = [NSURL fileURLWithPath:@(paths[i])];
        NSDraggingItem *item = [[NSDraggingItem alloc] initWithPasteboardWriter:url];
        NSPoint place = [window.contentView convertPoint:at fromView:nil];
        [item setDraggingFrame:NSMakeRect(place.x - 16 + 4 * (CGFloat)i, place.y - 16, 32, 32)
                      contents:[NSWorkspace.sharedWorkspace iconForFile:url.path]];
        [items addObject:item];
    }
    NSEvent *event = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDragged location:at
        modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:window.windowNumber
        context:nil eventNumber:0 clickCount:1 pressure:1];
    [window.contentView beginDraggingSessionWithItems:items event:event source:source];
    return true;
}
