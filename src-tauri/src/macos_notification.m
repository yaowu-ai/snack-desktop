#import <UserNotifications/UserNotifications.h>

typedef void (*SnackNotificationCompletion)(void *, const char *, NSInteger);
extern void snack_notification_open(uint64_t token, bool dismissed);

@interface SnackNotificationDelegate : NSObject <UNUserNotificationCenterDelegate>
@end

@implementation SnackNotificationDelegate
- (void)userNotificationCenter:(UNUserNotificationCenter *)center
       willPresentNotification:(UNNotification *)notification
         withCompletionHandler:(void (^)(UNNotificationPresentationOptions))completion {
    if (@available(macOS 11.0, *)) {
        completion(UNNotificationPresentationOptionBanner | UNNotificationPresentationOptionList | UNNotificationPresentationOptionSound);
    } else {
        completion(UNNotificationPresentationOptionAlert | UNNotificationPresentationOptionSound);
    }
}

- (void)userNotificationCenter:(UNUserNotificationCenter *)center
 didReceiveNotificationResponse:(UNNotificationResponse *)response
          withCompletionHandler:(void (^)(void))completion {
    NSNumber *token = response.notification.request.content.userInfo[@"snackToken"];
    if (token) {
        snack_notification_open(token.unsignedLongLongValue,
            [response.actionIdentifier isEqualToString:UNNotificationDismissActionIdentifier]);
    }
    completion();
}
@end

static UNUserNotificationCenter *snack_notification_center(void) {
    if (!NSBundle.mainBundle.bundleIdentifier) {
        return nil;
    }
    @try {
        UNUserNotificationCenter *center = UNUserNotificationCenter.currentNotificationCenter;
        if (!center) {
            return nil;
        }
        static SnackNotificationDelegate *delegate;
        if (!delegate) {
            delegate = [SnackNotificationDelegate new];
        }
        if (center.delegate != delegate) {
            center.delegate = delegate;
        }
        return center;
    } @catch (NSException *exception) {
        (void)exception;
        return nil;
    }
}

void snack_notification_initialize(void) {
    snack_notification_center();
}

void snack_notification_request(void *context, SnackNotificationCompletion completion) {
    UNUserNotificationCenter *center = snack_notification_center();
    if (!center) {
        completion(context, "unbundled", 0);
        return;
    }
    @try {
        [center requestAuthorizationWithOptions:(UNAuthorizationOptionAlert | UNAuthorizationOptionSound | UNAuthorizationOptionBadge)
            completionHandler:^(BOOL granted, NSError *error) {
            completion(context, error.domain.UTF8String, error ? error.code : granted);
        }];
    } @catch (NSException *exception) {
        const char *name = exception.name.UTF8String;
        completion(context, name ? name : "NSException", -1);
    }
}

void snack_notification_submit(const char *title, const char *body, const char *group,
                               const char *action, uint64_t token, void *context,
                               SnackNotificationCompletion completion) {
    UNUserNotificationCenter *center = snack_notification_center();
    if (!center) {
        completion(context, "unbundled", 0);
        return;
    }
    @try {
        UNMutableNotificationContent *content = [UNMutableNotificationContent new];
        content.title = [NSString stringWithUTF8String:title] ?: @"";
        content.body = [NSString stringWithUTF8String:body] ?: @"";
        content.threadIdentifier = [NSString stringWithUTF8String:group] ?: @"";
        content.sound = UNNotificationSound.defaultSound;
        content.userInfo = @{@"snackToken": @(token)};
        if (*action) {
            NSString *label = [NSString stringWithUTF8String:action] ?: @"";
            NSString *categoryId = [@"snack.open." stringByAppendingString:label];
            static NSMutableSet<UNNotificationCategory *> *categories;
            if (!categories) {
                categories = [NSMutableSet new];
            }
            UNNotificationAction *open = [UNNotificationAction actionWithIdentifier:@"open"
                title:label options:UNNotificationActionOptionForeground];
            UNNotificationCategory *category = [UNNotificationCategory categoryWithIdentifier:categoryId
                actions:@[open] intentIdentifiers:@[] options:UNNotificationCategoryOptionCustomDismissAction];
            [categories addObject:category];
            [center setNotificationCategories:categories];
            content.categoryIdentifier = categoryId;
        }
        UNNotificationRequest *request = [UNNotificationRequest requestWithIdentifier:NSUUID.UUID.UUIDString
            content:content trigger:nil];
        [center addNotificationRequest:request withCompletionHandler:^(NSError *error) {
            completion(context, error.domain.UTF8String, error.code);
        }];
    } @catch (NSException *exception) {
        const char *name = exception.name.UTF8String;
        completion(context, name ? name : "NSException", -1);
    }
}
