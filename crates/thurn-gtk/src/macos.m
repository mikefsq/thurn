#import <AppKit/AppKit.h>
#import <UserNotifications/UserNotifications.h>

// Follow the resolved appearance (including Auto and increased contrast)
// instead of reading the saved light/dark preference once at launch.
@interface ThurnAppearance : NSObject
@property(nonatomic) void (*apply)(bool);
@end

@implementation ThurnAppearance
- (void)observeValueForKeyPath:(NSString *)keyPath ofObject:(id)object
                        change:(NSDictionary *)change context:(void *)context {
    NSAppearanceName match = [NSApp.effectiveAppearance bestMatchFromAppearancesWithNames:
                              @[NSAppearanceNameAqua, NSAppearanceNameDarkAqua]];
    self.apply([match isEqualToString:NSAppearanceNameDarkAqua]);
}
@end

void thurn_follow_appearance(void (*apply)(bool)) {
    static ThurnAppearance *observer;
    if (observer) return;
    observer = [ThurnAppearance new];
    observer.apply = apply;
    [NSApp addObserver:observer forKeyPath:@"effectiveAppearance"
               options:NSKeyValueObservingOptionInitial | NSKeyValueObservingOptionNew
               context:NULL];
}

static const UNAuthorizationOptions notificationOptions =
    UNAuthorizationOptionAlert | UNAuthorizationOptionBadge;

// AppKit updates and the permission callback both use the main queue.
static int64_t unreadCount = -1;
static BOOL badgeRequested;
static BOOL badgeEnabled = YES; // Standalone GTK binaries use AppKit directly.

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

int64_t thurn_badge_count(void) {
    return NSApp.dockTile.badgeLabel.longLongValue;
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
    if (![NSBundle.mainBundle.bundleIdentifier isEqual:@"dev.thurn.Mail"]) return;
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

// Keep GTK's delegate responsible for file opens, Dock reopens and safe quit.
// NSApplication has a single, weak delegate, so retain this proxy ourselves.
@interface ThurnMenus : NSObject <NSApplicationDelegate>
@property(nonatomic, weak) id<NSApplicationDelegate> gtk;
@property(nonatomic, strong) NSMenu *dock;
@property(nonatomic, strong) NSStatusItem *status;
@end

@implementation ThurnMenus
- (BOOL)respondsToSelector:(SEL)selector {
    return [super respondsToSelector:selector] || [self.gtk respondsToSelector:selector];
}

- (id)forwardingTargetForSelector:(SEL)selector {
    return [self.gtk respondsToSelector:selector] ? self.gtk : [super forwardingTargetForSelector:selector];
}

- (NSMenu *)applicationDockMenu:(NSApplication *)sender {
    return self.dock;
}
@end

static ThurnMenus *menus;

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

// Matches tray/macos.rs. All pointers except the callback are borrowed for
// this call only. Parents appear before their children.
typedef struct {
    int32_t identifier, parent;
    const char *label;
    bool submenu, disabled, foreground;
} ThurnMenuItem;

void thurn_menus_update(const ThurnMenuItem *items, size_t count, bool status,
                        int64_t unread, void (*selectItem)(int32_t)) {
    if (!menus) {
        menus = [ThurnMenus new];
        menus.gtk = NSApp.delegate;
        NSApp.delegate = menus;
    }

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
    menus.dock = menu;
    NSStatusBar *bar = NSStatusBar.systemStatusBar;
    if (!status) {
        if (menus.status) [bar removeStatusItem:menus.status];
        menus.status = nil;
        return;
    }
    if (!menus.status) {
        menus.status = [bar statusItemWithLength:NSVariableStatusItemLength];
        menus.status.button.image = postHorn();
        menus.status.button.imagePosition = NSImageLeading;
        menus.status.button.toolTip = @"Thurn";
    }
    menus.status.button.title = unread > 0 ? @(unread).stringValue : @"";
    // The Dock supplies its own Quit. Use GTK’s normal termination checks here too.
    NSMenu *statusMenu = [menu copy];
    [statusMenu addItem:NSMenuItem.separatorItem];
    [statusMenu addItemWithTitle:@"Quit Thurn" action:@selector(terminate:) keyEquivalent:@""].target = NSApp;
    menus.status.menu = statusMenu;
}

void thurn_menus_remove(void) {
    if (!menus) return;
    if (menus.status) [NSStatusBar.systemStatusBar removeStatusItem:menus.status];
    if (NSApp.delegate == menus) NSApp.delegate = menus.gtk;
    menus = nil;
}
