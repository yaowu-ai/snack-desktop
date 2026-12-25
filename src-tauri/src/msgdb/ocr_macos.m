#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <Vision/Vision.h>
#import <dispatch/dispatch.h>
#include <stdlib.h>
#include <string.h>

static const size_t kMinOcrImageDimension = 64;
static const NSInteger kMaxOcrImageDimension = 2048;

static dispatch_queue_t snack_ocr_background_queue(void) {
    static dispatch_queue_t queue = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL,
            QOS_CLASS_BACKGROUND,
            0
        );
        queue = dispatch_queue_create("cn.yaowutech.snack.ocr.background", attr);
    });
    return queue;
}

static char *snack_macos_recognize_text_impl(const char *file_path, int *out_status) {
    @autoreleasepool {
        NSString *path = [NSString stringWithUTF8String:file_path];
        if (path == nil || path.length == 0) {
            if (out_status != NULL) {
                *out_status = 3;
            }
            return NULL;
        }

        NSURL *fileURL = [NSURL fileURLWithPath:path];
        NSDictionary *sourceOptions = @{
            (id)kCGImageSourceShouldCache : @NO,
        };
        CGImageSourceRef imageSource = CGImageSourceCreateWithURL(
            (__bridge CFURLRef)fileURL,
            (__bridge CFDictionaryRef)sourceOptions
        );
        if (imageSource == NULL) {
            if (out_status != NULL) {
                *out_status = 3;
            }
            return NULL;
        }

        // Downscale oversized images directly during decode (longest edge <= 2048px)
        // and disable ImageIO caching to keep peak memory and CPU/ANE usage low.
        NSDictionary *thumbOptions = @{
            (id)kCGImageSourceCreateThumbnailFromImageAlways : @YES,
            (id)kCGImageSourceCreateThumbnailWithTransform : @YES,
            (id)kCGImageSourceThumbnailMaxPixelSize : @(kMaxOcrImageDimension),
            (id)kCGImageSourceShouldCache : @NO,
            (id)kCGImageSourceShouldCacheImmediately : @NO,
        };
        CGImageRef cgImage = CGImageSourceCreateThumbnailAtIndex(
            imageSource,
            0,
            (__bridge CFDictionaryRef)thumbOptions
        );
        if (cgImage == NULL) {
            cgImage = CGImageSourceCreateImageAtIndex(imageSource, 0, NULL);
        }
        CFRelease(imageSource);
        if (cgImage == NULL) {
            if (out_status != NULL) {
                *out_status = 3;
            }
            return NULL;
        }

        size_t width = CGImageGetWidth(cgImage);
        size_t height = CGImageGetHeight(cgImage);
        if (width < kMinOcrImageDimension || height < kMinOcrImageDimension) {
            CGImageRelease(cgImage);
            if (out_status != NULL) {
                *out_status = 1;
            }
            return NULL;
        }

        NSMutableArray<NSString *> *lines = [NSMutableArray array];
        __block NSError *requestError = nil;

        VNRecognizeTextRequest *request = [[VNRecognizeTextRequest alloc]
            initWithCompletionHandler:^(VNRequest *req, NSError *err) {
                if (err != nil) {
                    requestError = err;
                    return;
                }
                for (VNRecognizedTextObservation *obs in req.results) {
                    VNRecognizedText *top = [[obs topCandidates:1] firstObject];
                    if (top != nil && top.string.length > 0) {
                        NSString *trimmed = [top.string
                            stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
                        if (trimmed.length > 0) {
                            [lines addObject:trimmed];
                        }
                    }
                }
            }];

        request.recognitionLevel = VNRequestTextRecognitionLevelAccurate;
        request.usesLanguageCorrection = YES;
        request.recognitionLanguages = @[ @"zh-Hans", @"zh-Hant", @"en-US" ];

        VNImageRequestHandler *handler = [[VNImageRequestHandler alloc]
            initWithCGImage:cgImage
                    options:@{}];
        NSError *performError = nil;
        BOOL ok = [handler performRequests:@[ request ] error:&performError];
        CGImageRelease(cgImage);

        if (!ok || performError != nil || requestError != nil) {
            if (out_status != NULL) {
                *out_status = 4;
            }
            return NULL;
        }

        if (lines.count == 0) {
            if (out_status != NULL) {
                *out_status = 1;
            }
            return NULL;
        }

        NSString *joined = [lines componentsJoinedByString:@"\n"];
        const char *utf8 = [joined UTF8String];
        if (utf8 == NULL || utf8[0] == '\0') {
            if (out_status != NULL) {
                *out_status = 1;
            }
            return NULL;
        }

        char *copy = strdup(utf8);
        if (copy == NULL) {
            if (out_status != NULL) {
                *out_status = 4;
            }
            return NULL;
        }

        if (out_status != NULL) {
            *out_status = 0;
        }
        return copy;
    }
}

// Status codes returned via out_status:
// 0 = done (text found)
// 1 = empty (no text recognized or image too small)
// 2 = unsupported
// 3 = invalid_image
// 4 = error
char *snack_macos_recognize_text_from_file(const char *file_path, int *out_status) {
    if (out_status != NULL) {
        *out_status = 4;
    }
    if (file_path == NULL || file_path[0] == '\0') {
        if (out_status != NULL) {
            *out_status = 3;
        }
        return NULL;
    }

    // Run Vision OCR on a dedicated QOS_CLASS_BACKGROUND serial queue so macOS
    // schedules it on efficiency cores and yields to audio recording/transcription.
    __block char *result = NULL;
    __block int status = 4;
    dispatch_sync(snack_ocr_background_queue(), ^{
        result = snack_macos_recognize_text_impl(file_path, &status);
    });
    if (out_status != NULL) {
        *out_status = status;
    }
    return result;
}

void snack_ocr_free_string(char *ptr) {
    if (ptr != NULL) {
        free(ptr);
    }
}
