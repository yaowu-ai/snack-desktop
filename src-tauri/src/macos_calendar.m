#import <EventKit/EventKit.h>
#import <Foundation/Foundation.h>
#import <dispatch/dispatch.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>

// EventKit has no read-only grant. This module does not call any write APIs.
static BOOL hasAccess(void) {
    EKAuthorizationStatus status = [EKEventStore authorizationStatusForEntityType:EKEntityTypeEvent];
    if (@available(macOS 14.0, *)) return status == EKAuthorizationStatusFullAccess;
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    return status == EKAuthorizationStatusAuthorized;
#pragma clang diagnostic pop
}

static BOOL requestAccess(EKEventStore *store) {
    dispatch_semaphore_t signal = dispatch_semaphore_create(0);
    void (^complete)(BOOL, NSError *) = ^(BOOL granted, NSError *error) {
        dispatch_semaphore_signal(signal);
    };
    dispatch_async(dispatch_get_main_queue(), ^{
        if (@available(macOS 14.0, *)) {
            [store requestFullAccessToEventsWithCompletion:complete];
        } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
            [store requestAccessToEntityType:EKEntityTypeEvent completion:complete];
#pragma clang diagnostic pop
        }
    });
    // Only a background worker waits. A late OS response is picked up on the next explicit attempt.
    return dispatch_semaphore_wait(signal, dispatch_time(DISPATCH_TIME_NOW, 90 * NSEC_PER_SEC)) == 0 && hasAccess();
}

static char *result(NSString *status, NSArray *items) {
    NSData *json = [NSJSONSerialization dataWithJSONObject:@{@"status":status,@"items":items}
                                                   options:0 error:NULL];
    if (!json) return NULL;
    return strndup(json.bytes, json.length);
}

char *snack_calendar_events(int64_t start, int64_t end, int32_t prompt) {
    @autoreleasepool {
        EKEventStore *store = [EKEventStore new];
        if (!hasAccess() && (!prompt || !requestAccess(store))) return result(@"denied", @[]);
        NSPredicate *query = [store predicateForEventsWithStartDate:[NSDate dateWithTimeIntervalSince1970:start / 1000.0]
                                                           endDate:[NSDate dateWithTimeIntervalSince1970:end / 1000.0]
                                                         calendars:nil];
        NSMutableArray *items = [NSMutableArray array];
        for (EKEvent *event in [store eventsMatchingPredicate:query]) {
            if (event.status == EKEventStatusCanceled || !event.eventIdentifier || !event.startDate || !event.endDate) continue;
            [items addObject:@{@"id":event.eventIdentifier, @"title":event.title ?: @"", @"location":event.location ?: @"",
                               @"start":@(llround(event.startDate.timeIntervalSince1970 * 1000)),
                               @"end":@(llround(event.endDate.timeIntervalSince1970 * 1000)), @"allDay":@(event.allDay)}];
            if (items.count >= 1000) break;
        }
        return result(@"connected", items);
    }
}

void snack_calendar_free(char *json) {
    free(json);
}
