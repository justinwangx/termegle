// Statically linked Objective-C bridge for macOS AVFoundation capture & Apple Vision.
#import <AVFoundation/AVFoundation.h>
#import <Vision/Vision.h>

@interface PortraitVision : NSObject
@property(nonatomic, strong) VNSequenceRequestHandler *handler;
@property(nonatomic, strong) VNGeneratePersonSegmentationRequest *segment;
@property(nonatomic, strong) VNDetectFaceRectanglesRequest *faces;
@property(nonatomic) CVPixelBufferRef pixels;
@property(nonatomic) NSUInteger index;
@property(nonatomic) CGRect face;
@end

@implementation PortraitVision
- (void)dealloc {
    if (_pixels) CVPixelBufferRelease(_pixels);
}
@end

void *tg_vision_create(void) {
    @autoreleasepool {
        if ([NSProcessInfo processInfo].operatingSystemVersion.majorVersion >= 12) {
            PortraitVision *v = [PortraitVision new];
            v.handler = [VNSequenceRequestHandler new];
            v.segment = [VNGeneratePersonSegmentationRequest new];
            v.segment.qualityLevel = VNGeneratePersonSegmentationRequestQualityLevelBalanced;
            v.segment.outputPixelFormat = kCVPixelFormatType_OneComponent8;
            v.faces = [VNDetectFaceRectanglesRequest new];
            return (__bridge_retained void *)v;
        }
        return NULL;
    }
}

void tg_release(void *object) { CFRelease(object); }

bool tg_vision_run(void *handle, const uint8_t *rgb, size_t w, size_t h,
                   float *mask, size_t capacity, size_t *size, float *head) {
    @autoreleasepool {
        PortraitVision *v = (__bridge PortraitVision *)handle;
        CVPixelBufferRef p = v.pixels;
        if (!p || CVPixelBufferGetWidth(p) != w || CVPixelBufferGetHeight(p) != h) {
            NSDictionary *attrs = @{(__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{}};
            if (CVPixelBufferCreate(NULL, w, h, kCVPixelFormatType_32BGRA,
                                    (__bridge CFDictionaryRef)attrs, &p) != kCVReturnSuccess) {
                return false;
            }
            if (v.pixels) CVPixelBufferRelease(v.pixels);
            v.pixels = p;
        }
        if (CVPixelBufferLockBaseAddress(p, 0) != kCVReturnSuccess) return false;
        uint8_t *base = CVPixelBufferGetBaseAddress(p);
        for (size_t y = 0; y < h; y++) {
            uint8_t *dst = base + y * CVPixelBufferGetBytesPerRow(p);
            for (size_t x = 0; x < w; x++, rgb += 3, dst += 4) {
                dst[0] = rgb[2];
                dst[1] = rgb[1];
                dst[2] = rgb[0];
                dst[3] = 255;
            }
        }
        CVPixelBufferUnlockBaseAddress(p, 0);

        bool detect = (v.index++ % 3) == 0;
        NSArray *requests = detect ? @[ v.segment, v.faces ] : @[ v.segment ];
        if (![v.handler performRequests:requests onCVPixelBuffer:p error:NULL]) return false;

        if (detect) {
            CGRect best = CGRectZero;
            for (VNFaceObservation *face in v.faces.results) {
                if (face.boundingBox.size.height > best.size.height) best = face.boundingBox;
            }
            v.face = best;
        }
        head[0] = CGRectGetMidX(v.face);
        head[1] = 1.0f - CGRectGetMidY(v.face) - 0.10f * v.face.size.height;
        head[2] = MIN(1.0f, 1.32f * v.face.size.height);

        CVPixelBufferRef m = v.segment.results.firstObject.pixelBuffer;
        if (!m || CVPixelBufferGetPixelFormatType(m) != kCVPixelFormatType_OneComponent8) return false;
        size[0] = CVPixelBufferGetWidth(m);
        size[1] = CVPixelBufferGetHeight(m);
        if (!size[0] || !size[1] || size[0] > capacity / size[1]) return false;

        if (CVPixelBufferLockBaseAddress(m, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return false;
        const uint8_t *data = CVPixelBufferGetBaseAddress(m);
        for (size_t y = 0; y < size[1]; y++) {
            const uint8_t *row = data + y * CVPixelBufferGetBytesPerRow(m);
            for (size_t x = 0; x < size[0]; x++) *mask++ = row[x] / 255.0f;
        }
        CVPixelBufferUnlockBaseAddress(m, kCVPixelBufferLock_ReadOnly);
        return true;
    }
}

@interface TerminalCamera : NSObject <AVCaptureVideoDataOutputSampleBufferDelegate>
@property(nonatomic, strong) AVCaptureSession *session;
@property(nonatomic, strong) NSCondition *available;
@property(nonatomic) CVPixelBufferRef latest;
@property(nonatomic) BOOL gotFirstFrame;
@end

@implementation TerminalCamera
- (void)captureOutput:(AVCaptureOutput *)output
    didOutputSampleBuffer:(CMSampleBufferRef)sample
           fromConnection:(AVCaptureConnection *)connection {
    (void)output;
    (void)connection;
    CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (!image) return;
    [_available lock];
    if (_latest) CVPixelBufferRelease(_latest);
    _latest = CVPixelBufferRetain(image);
    _gotFirstFrame = YES;
    [_available signal];
    [_available unlock];
}
- (void)dealloc {
    if (_latest) CVPixelBufferRelease(_latest);
}
@end

static NSArray<AVCaptureDevice *> *video_devices(void) {
    NSMutableArray<AVCaptureDevice *> *ordered = [NSMutableArray array];
    NSMutableSet<NSString *> *seen = [NSMutableSet set];

    void (^addDevice)(AVCaptureDevice *) = ^(AVCaptureDevice *dev) {
        if (!dev || !dev.uniqueID || [seen containsObject:dev.uniqueID]) return;
        [seen addObject:dev.uniqueID];
        [ordered addObject:dev];
    };

    // Put the system default camera first so index 0 is never a sleeping Continuity Camera.
    addDevice([AVCaptureDevice defaultDeviceWithMediaType:AVMediaTypeVideo]);

    // Prefer built-in cameras next, then external USB/display cameras, then Continuity Camera last.
    NSArray<AVCaptureDeviceType> *priorityTypes;
#if defined(__MAC_14_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_14_0
    if ([NSProcessInfo processInfo].operatingSystemVersion.majorVersion >= 14) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
        priorityTypes = @[
            AVCaptureDeviceTypeBuiltInWideAngleCamera,
            AVCaptureDeviceTypeExternal,
            AVCaptureDeviceTypeContinuityCamera,
        ];
#pragma clang diagnostic pop
    } else
#endif
    {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        priorityTypes = @[
            AVCaptureDeviceTypeBuiltInWideAngleCamera,
            AVCaptureDeviceTypeExternalUnknown,
        ];
#pragma clang diagnostic pop
    }

    for (AVCaptureDeviceType type in priorityTypes) {
        NSArray<AVCaptureDevice *> *found =
            [AVCaptureDeviceDiscoverySession discoverySessionWithDeviceTypes:@[ type ]
                                                                   mediaType:AVMediaTypeVideo
                                                                    position:AVCaptureDevicePositionUnspecified]
                .devices;
        for (AVCaptureDevice *dev in found) {
            addDevice(dev);
        }
    }
    return ordered;
}

bool tg_camera_name(size_t index, char *name, size_t capacity) {
    @autoreleasepool {
        NSArray<AVCaptureDevice *> *devices = video_devices();
        if (index >= devices.count || !capacity) return false;
        const char *utf8 = devices[index].localizedName.UTF8String;
        if (!utf8) return false;
        snprintf(name, capacity, "%s", utf8);
        return true;
    }
}

void *tg_camera_open(size_t index) {
    @autoreleasepool {
        NSArray<AVCaptureDevice *> *devices = video_devices();
        if (index >= devices.count) return NULL;
        if ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo] ==
            AVAuthorizationStatusNotDetermined) {
            dispatch_semaphore_t done = dispatch_semaphore_create(0);
            [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo
                                     completionHandler:^(BOOL granted) {
                                         (void)granted;
                                         dispatch_semaphore_signal(done);
                                     }];
            dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 60 * NSEC_PER_SEC));
        }
        if ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo] !=
            AVAuthorizationStatusAuthorized) {
            return NULL;
        }
        AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:devices[index] error:NULL];
        TerminalCamera *camera = [TerminalCamera new];
        camera.available = [NSCondition new];
        AVCaptureSession *session = [AVCaptureSession new];
        camera.session = session;
        [session beginConfiguration];
        if (!input || ![session canAddInput:input]) {
            [session commitConfiguration];
            return NULL;
        }
        [session addInput:input];
        if ([session canSetSessionPreset:AVCaptureSessionPreset640x480]) {
            session.sessionPreset = AVCaptureSessionPreset640x480;
        } else if ([session canSetSessionPreset:AVCaptureSessionPresetMedium]) {
            session.sessionPreset = AVCaptureSessionPresetMedium;
        }
        AVCaptureVideoDataOutput *output = [AVCaptureVideoDataOutput new];
        output.alwaysDiscardsLateVideoFrames = YES;
        output.videoSettings = @{
            (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_32BGRA)
        };
        [output setSampleBufferDelegate:camera
                                  queue:dispatch_queue_create("termegle.capture", DISPATCH_QUEUE_SERIAL)];
        if (![session canAddOutput:output]) {
            [session commitConfiguration];
            return NULL;
        }
        [session addOutput:output];
        [session commitConfiguration];
        [session startRunning];
        if (!session.running) return NULL;
        return (__bridge_retained void *)camera;
    }
}

bool tg_camera_read(void *handle, uint8_t *rgb, size_t w, size_t h) {
    @autoreleasepool {
        TerminalCamera *camera = (__bridge TerminalCamera *)handle;
        [camera.available lock];
        // First frame on macOS Tahoe / Continuity / Studio Display can take >3s to spin up.
        NSTimeInterval timeout = camera.gotFirstFrame ? 5.0 : 10.0;
        NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:timeout];
        while (!camera.latest && [camera.available waitUntilDate:deadline]) {}
        CVPixelBufferRef p = camera.latest;
        camera.latest = NULL;
        [camera.available unlock];
        if (!p) return false;
        if (CVPixelBufferGetPixelFormatType(p) != kCVPixelFormatType_32BGRA ||
            CVPixelBufferLockBaseAddress(p, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
            CVPixelBufferRelease(p);
            return false;
        }
        size_t sw = CVPixelBufferGetWidth(p), sh = CVPixelBufferGetHeight(p);
        if (sw == 0 || sh == 0) {
            CVPixelBufferUnlockBaseAddress(p, kCVPixelBufferLock_ReadOnly);
            CVPixelBufferRelease(p);
            return false;
        }
        size_t cw = MIN(sw, sh * w / h), ch = MIN(sh, sw * h / w);
        const uint8_t *data = CVPixelBufferGetBaseAddress(p);
        for (size_t y = 0; y < h; y++) {
            const uint8_t *row = data + ((sh - ch) / 2 + y * ch / h) * CVPixelBufferGetBytesPerRow(p);
            for (size_t x = 0; x < w; x++, rgb += 3) {
                const uint8_t *px = row + 4 * ((sw - cw) / 2 + x * cw / w);
                rgb[0] = px[2];
                rgb[1] = px[1];
                rgb[2] = px[0];
            }
        }
        CVPixelBufferUnlockBaseAddress(p, kCVPixelBufferLock_ReadOnly);
        CVPixelBufferRelease(p);
        return true;
    }
}

void tg_camera_close(void *handle) {
    @autoreleasepool {
        TerminalCamera *camera = (__bridge_transfer TerminalCamera *)handle;
        [camera.session stopRunning];
    }
}
