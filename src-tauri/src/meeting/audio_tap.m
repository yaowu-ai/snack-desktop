// Core Audio owns the system-audio permission prompt. No ScreenCaptureKit or
// private TCC API is used. This bridge is linked into the app, not a helper.
#import <Foundation/Foundation.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <dlfcn.h>

typedef void (*SnackAudioCallback)(const float *, size_t, double, void *);
typedef struct {
    AudioObjectID tap;
    AudioObjectID device;
    AudioDeviceIOProcID proc;
    bool started;
    double sampleRate;
    SnackAudioCallback callback;
    void *context;
} SnackAudioTap;

// Core Audio has no public authorization-status API for process taps. Query
// the matching TCC service dynamically so this remains an optional capability
// and never falls back to the unrelated screen-recording preflight.
int32_t snack_audio_capture_permission_status(void) {
    typedef int (*TCCAccessPreflightFn)(CFStringRef, CFDictionaryRef);
    void *handle = dlopen("/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC", RTLD_NOW);
    if (!handle) return -1;
    TCCAccessPreflightFn preflight = (TCCAccessPreflightFn)dlsym(handle, "TCCAccessPreflight");
    if (!preflight) { dlclose(handle); return -1; }
    int result = preflight(CFSTR("kTCCServiceAudioCapture"), NULL);
    dlclose(handle);
    return result;
}

// The mono tap delivers packed Float32 samples. The callback borrows the buffer
// only for this invocation; Rust copies/resamples into its bounded audio queue.
static OSStatus receiveAudio(AudioObjectID device, const AudioTimeStamp *now,
                             const AudioBufferList *input, const AudioTimeStamp *inputTime,
                             AudioBufferList *output, const AudioTimeStamp *outputTime,
                             void *context) {
    SnackAudioTap *tap = context;
    if (input && input->mNumberBuffers == 1) {
        const AudioBuffer *buffer = &input->mBuffers[0];
        if (buffer->mData && buffer->mNumberChannels == 1 && buffer->mDataByteSize > 0) {
            tap->callback(buffer->mData, buffer->mDataByteSize / sizeof(float),
                          tap->sampleRate, tap->context);
        }
    }
    return noErr;
}

void snack_audio_tap_stop(void *handle) {
    if (!handle) return;
    SnackAudioTap *tap = handle;
    if (tap->started) AudioDeviceStop(tap->device, tap->proc);
    if (tap->proc) AudioDeviceDestroyIOProcID(tap->device, tap->proc);
    if (tap->device) AudioHardwareDestroyAggregateDevice(tap->device);
    if (@available(macOS 14.2, *)) {
        if (tap->tap) AudioHardwareDestroyProcessTap(tap->tap);
    }
    free(tap);
}

// stage: 0 = OS unsupported, 1 = create tap, 2 = format, 3 = aggregate,
// 4 = callback, 5 = start. Return the actual OSStatus rather than describing
// every hardware error as a privacy denial.
void *snack_audio_tap_start(SnackAudioCallback callback, void *context,
                           int32_t *error, uint32_t *stage) {
    *stage = 0;
    *error = 0;
    if (@available(macOS 14.2, *)) {
        @autoreleasepool {
            SnackAudioTap *tap = calloc(1, sizeof(SnackAudioTap));
            if (!tap) { *error = -108; return NULL; }
            tap->callback = callback;
            tap->context = context;
            CATapDescription *description = [[CATapDescription alloc]
                initMonoGlobalTapButExcludeProcesses:@[]];
            description.name = @"Snack meeting system audio";
            description.privateTap = YES;
            description.muteBehavior = CATapUnmuted;
            *stage = 1;
            *error = AudioHardwareCreateProcessTap(description, &tap->tap);
            if (*error) { snack_audio_tap_stop(tap); return NULL; }

            *stage = 2;
            AudioStreamBasicDescription format = {0};
            UInt32 size = sizeof(format);
            AudioObjectPropertyAddress address = { kAudioTapPropertyFormat,
                kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
            *error = AudioObjectGetPropertyData(tap->tap, &address, 0, NULL, &size, &format);
            if (!*error && (format.mFormatID != kAudioFormatLinearPCM ||
                !(format.mFormatFlags & kAudioFormatFlagIsFloat) ||
                (format.mFormatFlags & kAudioFormatFlagIsBigEndian) ||
                format.mBitsPerChannel != 32 || format.mChannelsPerFrame != 1 ||
                format.mBytesPerFrame != sizeof(float) || format.mSampleRate <= 0)) {
                *error = kAudioDeviceUnsupportedFormatError;
            }
            if (*error) { snack_audio_tap_stop(tap); return NULL; }
            tap->sampleRate = format.mSampleRate;
            NSDictionary *aggregate = @{
                @kAudioAggregateDeviceNameKey: @"Snack meeting audio tap",
                @kAudioAggregateDeviceUIDKey: NSUUID.UUID.UUIDString,
                @kAudioAggregateDeviceIsPrivateKey: @YES,
                @kAudioAggregateDeviceTapAutoStartKey: @YES,
                @kAudioAggregateDeviceTapListKey: @[@{
                    @kAudioSubTapUIDKey: description.UUID.UUIDString,
                    @kAudioSubTapDriftCompensationKey: @YES
                }]
            };
            *stage = 3;
            *error = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)aggregate, &tap->device);
            if (*error) { snack_audio_tap_stop(tap); return NULL; }
            *stage = 4;
            *error = AudioDeviceCreateIOProcID(tap->device, receiveAudio, tap, &tap->proc);
            if (*error) { snack_audio_tap_stop(tap); return NULL; }
            *stage = 5;
            // First use triggers macOS's system-audio-only permission dialog.
            *error = AudioDeviceStart(tap->device, tap->proc);
            if (*error) { snack_audio_tap_stop(tap); return NULL; }
            tap->started = true;
            return tap;
        }
    }
    *error = -1;
    return NULL;
}

// Returns 1 while any process is actively using the default audio input device.
// Reading this Core Audio property does not open the microphone or prompt for access.
static AudioObjectID default_input_device(void) {
    AudioObjectID device = kAudioObjectUnknown;
    UInt32 size = sizeof(device);
    AudioObjectPropertyAddress defaultInput = {
        kAudioHardwarePropertyDefaultInputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    OSStatus status = AudioObjectGetPropertyData(
        kAudioObjectSystemObject, &defaultInput, 0, NULL, &size, &device);
    if (status != noErr) return kAudioObjectUnknown;
    return device;
}

int32_t snack_audio_input_active(void) {
    AudioObjectID device = default_input_device();
    if (device == kAudioObjectUnknown) return 0;

    UInt32 running = 0;
    UInt32 size = sizeof(running);
    AudioObjectPropertyAddress inputRunning = {
        kAudioDevicePropertyDeviceIsRunningSomewhere,
        kAudioDevicePropertyScopeInput,
        kAudioObjectPropertyElementMain
    };
    OSStatus status = AudioObjectGetPropertyData(device, &inputRunning, 0, NULL, &size, &running);
    if (status != noErr) {
        running = 0;
        size = sizeof(running);
        AudioObjectPropertyAddress anywhereRunning = {
            kAudioDevicePropertyDeviceIsRunningSomewhere,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        status = AudioObjectGetPropertyData(device, &anywhereRunning, 0, NULL, &size, &running);
        if (status != noErr) return 0;
    }
    return running != 0 ? 1 : 0;
}

typedef void (*SnackAudioInputCallback)(int32_t active, void *context);

@interface SnackAudioInputMonitor : NSObject {
    dispatch_queue_t _queue;
    AudioObjectID _device;
    AudioObjectPropertyAddress _runningAddress;
    BOOL _hasRunningListener;
    BOOL _hasDefaultListener;
    BOOL _stopped;
    SnackAudioInputCallback _callback;
    void *_context;
    AudioObjectPropertyListenerBlock _defaultDeviceBlock;
    AudioObjectPropertyListenerBlock _runningBlock;
}
- (instancetype)initWithCallback:(SnackAudioInputCallback)callback context:(void *)context;
- (void)stop;
@end

@implementation SnackAudioInputMonitor

- (void)detachDeviceListenerLocked {
    if (_hasRunningListener && _device != kAudioObjectUnknown && _runningBlock) {
        AudioObjectRemovePropertyListenerBlock(_device, &_runningAddress, _queue, _runningBlock);
    }
    _hasRunningListener = NO;
    _device = kAudioObjectUnknown;
}

- (void)attachDeviceListenerLocked {
    [self detachDeviceListenerLocked];
    AudioObjectID device = default_input_device();
    if (device == kAudioObjectUnknown || !_runningBlock) return;
    AudioObjectPropertyAddress inputRunning = {
        kAudioDevicePropertyDeviceIsRunningSomewhere,
        kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyElementMain
    };
    OSStatus status =
        AudioObjectAddPropertyListenerBlock(device, &inputRunning, _queue, _runningBlock);
    if (status != noErr) {
        AudioObjectPropertyAddress globalRunning = {
            kAudioDevicePropertyDeviceIsRunningSomewhere,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        status =
            AudioObjectAddPropertyListenerBlock(device, &globalRunning, _queue, _runningBlock);
        if (status == noErr) {
            _runningAddress = globalRunning;
            _device = device;
            _hasRunningListener = YES;
        }
    } else {
        _runningAddress = inputRunning;
        _device = device;
        _hasRunningListener = YES;
    }
}

- (instancetype)initWithCallback:(SnackAudioInputCallback)callback context:(void *)context {
    self = [super init];
    if (!self) return nil;
    _queue = dispatch_queue_create("cn.yaowutech.snack.audio-input-monitor", DISPATCH_QUEUE_SERIAL);
    _device = kAudioObjectUnknown;
    _callback = callback;
    _context = context;

    __weak SnackAudioInputMonitor *weakSelf = self;
    _runningBlock = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
        (void)inNumberAddresses;
        (void)inAddresses;
        SnackAudioInputMonitor *strongSelf = weakSelf;
        if (!strongSelf || strongSelf->_stopped || !strongSelf->_callback) return;
        strongSelf->_callback(snack_audio_input_active(), strongSelf->_context);
    };
    _defaultDeviceBlock = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
        (void)inNumberAddresses;
        (void)inAddresses;
        SnackAudioInputMonitor *strongSelf = weakSelf;
        if (!strongSelf || strongSelf->_stopped) return;
        [strongSelf attachDeviceListenerLocked];
        if (strongSelf->_callback) {
            strongSelf->_callback(snack_audio_input_active(), strongSelf->_context);
        }
    };

    dispatch_sync(_queue, ^{
        AudioObjectPropertyAddress defaultInput = {
            kAudioHardwarePropertyDefaultInputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        if (AudioObjectAddPropertyListenerBlock(
                kAudioObjectSystemObject, &defaultInput, self->_queue, self->_defaultDeviceBlock) == noErr) {
            self->_hasDefaultListener = YES;
        }
        [self attachDeviceListenerLocked];
    });
    return self;
}

- (void)stop {
    dispatch_sync(_queue, ^{
        if (self->_stopped) return;
        self->_stopped = YES;
        self->_callback = NULL;
        self->_context = NULL;
        if (self->_hasDefaultListener && self->_defaultDeviceBlock) {
            AudioObjectPropertyAddress defaultInput = {
                kAudioHardwarePropertyDefaultInputDevice,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            AudioObjectRemovePropertyListenerBlock(
                kAudioObjectSystemObject, &defaultInput, self->_queue, self->_defaultDeviceBlock);
            self->_hasDefaultListener = NO;
        }
        [self detachDeviceListenerLocked];
        self->_defaultDeviceBlock = nil;
        self->_runningBlock = nil;
    });
}

@end

void *snack_audio_input_monitor_start(SnackAudioInputCallback callback, void *context) {
    if (!callback) return NULL;
    @autoreleasepool {
        SnackAudioInputMonitor *monitor =
            [[SnackAudioInputMonitor alloc] initWithCallback:callback context:context];
        if (!monitor) return NULL;
        return (__bridge_retained void *)monitor;
    }
}

void snack_audio_input_monitor_stop(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        SnackAudioInputMonitor *monitor = (__bridge_transfer SnackAudioInputMonitor *)handle;
        [monitor stop];
    }
}
