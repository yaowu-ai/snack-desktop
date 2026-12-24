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

// EventKit participants may have a display name, an address only, or neither.
// Keep the agenda local and omit addresses without a display name.
static NSArray *participantNames(EKEvent *event) {
    NSMutableArray *names = [NSMutableArray array];
    for (EKParticipant *person in event.attendees) {
        if (person.name.length) [names addObject:person.name];
        if (names.count >= 100) break;
    }
    return names;
}

static NSString *repeatFrequency(EKEvent *event) {
    EKRecurrenceRule *rule = event.recurrenceRules.firstObject;
    if (!rule) return event.hasRecurrenceRules ? @"recurring" : nil;
    if (rule.interval != 1 || event.recurrenceRules.count != 1) return @"recurring";
    switch (rule.frequency) {
        case EKRecurrenceFrequencyDaily: return @"daily";
        case EKRecurrenceFrequencyWeekly: return @"weekly";
        case EKRecurrenceFrequencyMonthly: return @"monthly";
        case EKRecurrenceFrequencyYearly: return @"yearly";
        default: return @"recurring";
    }
}

static NSDictionary *agendaItem(EKEvent *event) {
    NSString *notes = event.notes ?: @"";
    if (notes.length > 1000) {
        NSRange range = [notes rangeOfComposedCharacterSequencesForRange:NSMakeRange(0, 1000)];
        notes = [notes substringWithRange:range];
    }
    return @{@"id":event.eventIdentifier, @"title":event.title ?: @"", @"location":event.location ?: @"",
             @"start":@(llround(event.startDate.timeIntervalSince1970 * 1000)),
             @"end":@(llround(event.endDate.timeIntervalSince1970 * 1000)), @"allDay":@(event.allDay),
             @"description":notes, @"organizer":event.organizer.name ?: @"", @"attendees":participantNames(event),
             @"attendeeCount":@(event.attendees.count), @"recurrence":repeatFrequency(event) ?: (id)[NSNull null]};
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
            [items addObject:agendaItem(event)];
            if (items.count >= 1000) break;
        }
        return result(@"connected", items);
    }
}

void snack_calendar_free(char *json) {
    free(json);
}
