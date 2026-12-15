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
