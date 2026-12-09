#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>

#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

enum {
    SL_MACOS_ERR_NONE = 0,
    SL_MACOS_ERR_PERMISSION_DENIED = 1,
    SL_MACOS_ERR_DISPLAY_CHANGED = 2,
    SL_MACOS_ERR_ENCODER_FAILED = 3,
    SL_MACOS_ERR_FRAME_DROPPED = 4,
    SL_MACOS_ERR_UNSUPPORTED = 5,
};

typedef void (*SlMacosFrameCallback)(
    void *user_data,
    const uint8_t *data,
    size_t data_len,
    const uint8_t *avcc,
    size_t avcc_len,
    int32_t nal_len_size,
    uint64_t pts_us,
    int32_t is_keyframe,
    float capture_ms,
    float encode_ms
);

typedef void (*SlMacosErrorCallback)(
    void *user_data,
    int32_t err_code,
    const char *message
);

// Exported C ABI prototypes.
int32_t sl_macos_hw_probe_h264(void);
void *sl_macos_hw_start(
    uint32_t display_id,
    uint16_t width,
    uint16_t height,
    uint32_t target_fps,
    uint32_t bitrate_bps,
    uint8_t profile_idc,
    SlMacosFrameCallback frame_cb,
    SlMacosErrorCallback err_cb,
    void *user_data,
    int32_t *out_err_code,
    char *err_buf,
    size_t err_buf_len
);
int32_t sl_macos_hw_force_keyframe(void *ctx);
void sl_macos_hw_mark_next_keyframe(void *ctx);
int32_t sl_macos_hw_update_bitrate(void *ctx, uint32_t bitrate_bps);
void sl_macos_hw_stop(void *ctx);
int32_t sl_macos_hw_encode_synthetic_smoke(
    uint16_t width,
    uint16_t height,
    uint32_t target_fps,
    uint8_t profile_idc,
    SlMacosFrameCallback frame_cb,
    void *user_data
);
void *sl_macos_hw_start_synthetic_retained_session(
    uint16_t width,
    uint16_t height,
    uint32_t target_fps,
    uint8_t profile_idc,
    SlMacosFrameCallback frame_cb,
    SlMacosErrorCallback err_cb,
    void *user_data
);

typedef struct {
    uint64_t submit_ns;
    float capture_ms;
} SlFrameSubmitMeta;

static inline uint64_t sl_now_ns(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static void sl_write_err(char *buf, size_t buf_len, const char *msg) {
    if (buf == NULL || buf_len == 0) {
        return;
    }
    if (msg == NULL) {
        buf[0] = '\0';
        return;
    }
    snprintf(buf, buf_len, "%s", msg);
}

static CFStringRef sl_profile_level_for_idc(uint8_t profile_idc) {
    switch (profile_idc) {
        case 0x64:
            return kVTProfileLevel_H264_High_AutoLevel;
        case 0x4D:
            return kVTProfileLevel_H264_Main_AutoLevel;
        default:
            return kVTProfileLevel_H264_Baseline_AutoLevel;
    }
}

static OSStatus sl_apply_bitrate_properties(
    VTCompressionSessionRef session,
    uint32_t bitrate_bps
) {
    uint32_t clamped = bitrate_bps < 500000U ? 500000U : bitrate_bps;
    OSStatus status = VTSessionSetProperty(
        session,
        kVTCompressionPropertyKey_AverageBitRate,
        (__bridge CFNumberRef)@(clamped)
    );
    if (status != noErr) {
        return status;
    }

    // Soft peak cap at ~2.5x average bitrate over a 1.0 s window so high-resolution
    // motion bursts never trigger VideoToolbox frame drops & IDR rollover storms.
    uint64_t bytesPerSec = ((uint64_t)clamped * 25ULL) / 80ULL;
    if (bytesPerSec < 250000ULL) {
        bytesPerSec = 250000ULL;
    }
    NSArray<NSNumber *> *limits = @[ @(bytesPerSec), @(1.0) ];
    OSStatus limitStatus = VTSessionSetProperty(
        session,
        kVTCompressionPropertyKey_DataRateLimits,
        (__bridge CFArrayRef)limits
    );
    if (limitStatus != noErr && limitStatus != kVTPropertyNotSupportedErr) {
        return limitStatus;
    }
    return noErr;
}

static OSStatus sl_verify_vt_using_hardware(VTCompressionSessionRef session) {
    CFTypeRef usingHwRef = NULL;
    OSStatus status = VTSessionCopyProperty(
        session,
        kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
        kCFAllocatorDefault,
        &usingHwRef
    );
    bool usingHw = (status == noErr &&
                    usingHwRef != NULL &&
                    CFGetTypeID(usingHwRef) == CFBooleanGetTypeID() &&
                    CFBooleanGetValue((CFBooleanRef)usingHwRef));
    if (usingHwRef != NULL) {
        CFRelease(usingHwRef);
    }
    if (!usingHw) {
        return kVTCouldNotFindVideoEncoderErr;
    }
    return noErr;
}

static OSStatus sl_configure_vt_session(
    VTCompressionSessionRef session,
    uint32_t target_fps,
    uint32_t bitrate_bps,
    uint8_t profile_idc
) {
    uint32_t fps = target_fps > 0 ? target_fps : 60U;
    OSStatus status = noErr;

    status = VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    if (status != noErr) {
        return status;
    }

    status = VTSessionSetProperty(
        session,
        kVTCompressionPropertyKey_AllowFrameReordering,
        kCFBooleanFalse
    );
    if (status != noErr) {
        return status;
    }

    // Prioritize low-latency high-FPS real-time encoding on Apple Silicon at high resolutions
    // (2560x1664 / 2940x1912 / 4K): disable power-saving throttling, zero frame delay, and
    // select speed-over-quality mode where supported by the OS.
    OSStatus optStatus = noErr;
    if (@available(macOS 10.14, *)) {
        optStatus = VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_MaximizePowerEfficiency,
            kCFBooleanFalse
        );
        if (optStatus != noErr && optStatus != kVTPropertyNotSupportedErr) {
            return optStatus;
        }
    }

    optStatus = VTSessionSetProperty(
        session,
        kVTCompressionPropertyKey_MaxFrameDelayCount,
        (__bridge CFNumberRef)@(0)
    );
    if (optStatus != noErr && optStatus != kVTPropertyNotSupportedErr) {
        return optStatus;
    }

    if (@available(macOS 14.0, *)) {
        optStatus = VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
            kCFBooleanTrue
        );
        if (optStatus != noErr && optStatus != kVTPropertyNotSupportedErr) {
            return optStatus;
        }
    }

    status = VTSessionSetProperty(
        session,
        kVTCompressionPropertyKey_ProfileLevel,
        sl_profile_level_for_idc(profile_idc)
    );
    if (status != noErr) {
        return status;
    }

    status = sl_apply_bitrate_properties(session, bitrate_bps);
    if (status != noErr) {
        return status;
    }

    status = VTSessionSetProperty(
        session,
        kVTCompressionPropertyKey_ExpectedFrameRate,
        (__bridge CFNumberRef)@(fps)
    );
    if (status != noErr && status != kVTPropertyNotSupportedErr) {
        return status;
    }

    uint32_t maxKeyInterval = fps * 3U;
    status = VTSessionSetProperty(
        session,
        kVTCompressionPropertyKey_MaxKeyFrameInterval,
        (__bridge CFNumberRef)@(maxKeyInterval)
    );
    if (status != noErr && status != kVTPropertyNotSupportedErr) {
        return status;
    }

    status = VTSessionSetProperty(
        session,
        kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
        (__bridge CFNumberRef)@(3.0)
    );
    if (status != noErr && status != kVTPropertyNotSupportedErr) {
        return status;
    }

    status = VTCompressionSessionPrepareToEncodeFrames(session);
    if (status != noErr) {
        return status;
    }
    return sl_verify_vt_using_hardware(session);
}

static OSStatus sl_create_hw_vt_session(
    int32_t width,
    int32_t height,
    VTCompressionOutputCallback callback,
    void *refcon,
    VTCompressionSessionRef *out_session
) {
    CFMutableDictionaryRef spec = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        2,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (spec == NULL) {
        return kVTAllocationFailedErr;
    }
    CFDictionarySetValue(
        spec,
        kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
        kCFBooleanTrue
    );
    CFDictionarySetValue(
        spec,
        kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
        kCFBooleanTrue
    );

    OSStatus status = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        width,
        height,
        kCMVideoCodecType_H264,
        spec,
        NULL,
        NULL,
        callback,
        refcon,
        out_session
    );
    CFRelease(spec);
    return status;
}

static uint8_t *sl_build_avcc_fallback_from_fmt_desc(
    CMFormatDescriptionRef fmt_desc,
    int32_t nal_header_len,
    size_t *out_len
) {
    *out_len = 0;
    const uint8_t *spsPtr = NULL;
    size_t spsLen = 0;
    const uint8_t *ppsPtr = NULL;
    size_t ppsLen = 0;

    if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            fmt_desc, 0, &spsPtr, &spsLen, NULL, NULL) != noErr ||
        spsPtr == NULL || spsLen < 4 || spsLen > 65535) {
        return NULL;
    }
    if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            fmt_desc, 1, &ppsPtr, &ppsLen, NULL, NULL) != noErr ||
        ppsPtr == NULL || ppsLen == 0 || ppsLen > 65535) {
        return NULL;
    }

    size_t total = 11U + spsLen + ppsLen;
    uint8_t *buf = (uint8_t *)malloc(total);
    if (buf == NULL) {
        return NULL;
    }

    uint8_t lenMinusOne = (nal_header_len >= 1 && nal_header_len <= 4)
        ? (uint8_t)(nal_header_len - 1)
        : 3U;

    size_t pos = 0;
    buf[pos++] = 1;
    buf[pos++] = spsPtr[1];
    buf[pos++] = spsPtr[2];
    buf[pos++] = spsPtr[3];
    buf[pos++] = (uint8_t)(0xFCU | (lenMinusOne & 0x03U));
    buf[pos++] = 0xE1U;
    buf[pos++] = (uint8_t)((spsLen >> 8) & 0xFFU);
    buf[pos++] = (uint8_t)(spsLen & 0xFFU);
    memcpy(buf + pos, spsPtr, spsLen);
    pos += spsLen;
    buf[pos++] = 1;
    buf[pos++] = (uint8_t)((ppsLen >> 8) & 0xFFU);
    buf[pos++] = (uint8_t)(ppsLen & 0xFFU);
    memcpy(buf + pos, ppsPtr, ppsLen);
    pos += ppsLen;

    *out_len = pos;
    return buf;
}

typedef struct {
    const uint8_t *payload;
    size_t payload_len;
    uint8_t *heap_copy;
    const uint8_t *avcc;
    size_t avcc_len;
    uint8_t *avcc_heap_copy;
    int32_t nal_len_size;
    uint64_t pts_us;
    int32_t is_keyframe;
} SlExtractedSample;

static void sl_free_extracted_sample(SlExtractedSample *sample) {
    if (sample->heap_copy != NULL) {
        free(sample->heap_copy);
        sample->heap_copy = NULL;
    }
    if (sample->avcc_heap_copy != NULL) {
        free(sample->avcc_heap_copy);
        sample->avcc_heap_copy = NULL;
    }
}

static bool sl_extract_sample_buffer(
    CMSampleBufferRef sample_buffer,
    CMFormatDescriptionRef *io_last_fmt_desc,
    SlExtractedSample *out,
    char *err_buf,
    size_t err_buf_len
) {
    memset(out, 0, sizeof(*out));
    out->nal_len_size = 4;

    if (sample_buffer == NULL) {
        sl_write_err(err_buf, err_buf_len, "VideoToolbox output sample buffer is null");
        return false;
    }
    if (!CMSampleBufferDataIsReady(sample_buffer)) {
        sl_write_err(err_buf, err_buf_len, "VideoToolbox output sample buffer data is not ready");
        return false;
    }

    bool isKeyframe = false;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, false);
    if (attachments != NULL && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (dict != NULL) {
            CFBooleanRef notSync =
                (CFBooleanRef)CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
            isKeyframe = (notSync == NULL || notSync == kCFBooleanFalse);
        }
    } else {
        isKeyframe = true;
    }
    out->is_keyframe = isKeyframe ? 1 : 0;

    CMFormatDescriptionRef fmtDesc = CMSampleBufferGetFormatDescription(sample_buffer);
    bool fmtChanged = false;
    if (fmtDesc != NULL) {
        int nalLenTmp = 4;
        OSStatus psStatus = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            fmtDesc, 0, NULL, NULL, NULL, &nalLenTmp
        );
        if (psStatus == noErr && (nalLenTmp == 1 || nalLenTmp == 2 || nalLenTmp == 4)) {
            out->nal_len_size = (int32_t)nalLenTmp;
        }

        if (io_last_fmt_desc != NULL) {
            if (*io_last_fmt_desc == NULL || !CFEqual(*io_last_fmt_desc, fmtDesc)) {
                fmtChanged = true;
                if (*io_last_fmt_desc != NULL) {
                    CFRelease(*io_last_fmt_desc);
                }
                *io_last_fmt_desc = (CMFormatDescriptionRef)CFRetain(fmtDesc);
            }
        } else {
            fmtChanged = true;
        }

        if (isKeyframe || fmtChanged) {
            CFTypeRef extAtomsRef = CMFormatDescriptionGetExtension(
                fmtDesc,
                kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms
            );
            if (extAtomsRef != NULL && CFGetTypeID(extAtomsRef) == CFDictionaryGetTypeID()) {
                CFTypeRef avccVal =
                    CFDictionaryGetValue((CFDictionaryRef)extAtomsRef, CFSTR("avcC"));
                if (avccVal != NULL && CFGetTypeID(avccVal) == CFDataGetTypeID()) {
                    CFIndex len = CFDataGetLength((CFDataRef)avccVal);
                    if (len > 0) {
                        out->avcc = CFDataGetBytePtr((CFDataRef)avccVal);
                        out->avcc_len = (size_t)len;
                    }
                }
            }
            if (out->avcc == NULL) {
                size_t fallbackLen = 0;
                uint8_t *fallback =
                    sl_build_avcc_fallback_from_fmt_desc(fmtDesc, out->nal_len_size, &fallbackLen);
                if (fallback != NULL && fallbackLen > 0) {
                    out->avcc_heap_copy = fallback;
                    out->avcc = fallback;
                    out->avcc_len = fallbackLen;
                } else if (fallback != NULL) {
                    free(fallback);
                }
            }
        }
    }

    if (isKeyframe && (out->avcc == NULL || out->avcc_len == 0)) {
        sl_write_err(err_buf, err_buf_len, "VideoToolbox keyframe is missing avcC configuration");
        sl_free_extracted_sample(out);
        return false;
    }

    CMBlockBufferRef blockBuffer = CMSampleBufferGetDataBuffer(sample_buffer);
    if (blockBuffer == NULL) {
        sl_write_err(err_buf, err_buf_len, "VideoToolbox sample buffer is missing CMBlockBuffer");
        sl_free_extracted_sample(out);
        return false;
    }
    size_t totalLen = CMBlockBufferGetDataLength(blockBuffer);
    if (totalLen == 0) {
        sl_write_err(
            err_buf,
            err_buf_len,
            "VideoToolbox non-dropped sample buffer has zero-length payload"
        );
        sl_free_extracted_sample(out);
        return false;
    }

    char *contiguousPtr = NULL;
    size_t lengthAtOffset = 0;
    size_t totalLengthOut = 0;
    OSStatus bbStatus = CMBlockBufferGetDataPointer(
        blockBuffer,
        0,
        &lengthAtOffset,
        &totalLengthOut,
        &contiguousPtr
    );
    if (bbStatus == kCMBlockBufferNoErr &&
        contiguousPtr != NULL &&
        lengthAtOffset == totalLengthOut &&
        totalLengthOut == totalLen) {
        out->payload = (const uint8_t *)contiguousPtr;
        out->payload_len = totalLen;
    } else {
        uint8_t *copyBuf = (uint8_t *)malloc(totalLen);
        if (copyBuf == NULL) {
            sl_write_err(
                err_buf,
                err_buf_len,
                "failed to allocate VideoToolbox sample copy buffer"
            );
            sl_free_extracted_sample(out);
            return false;
        }
        OSStatus copyStatus = CMBlockBufferCopyDataBytes(blockBuffer, 0, totalLen, copyBuf);
        if (copyStatus != kCMBlockBufferNoErr) {
            char msg[128];
            snprintf(
                msg,
                sizeof(msg),
                "CMBlockBufferCopyDataBytes failed (OSStatus %d)",
                (int)copyStatus
            );
            sl_write_err(err_buf, err_buf_len, msg);
            free(copyBuf);
            sl_free_extracted_sample(out);
            return false;
        }
        out->heap_copy = copyBuf;
        out->payload = copyBuf;
        out->payload_len = totalLen;
    }

    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sample_buffer);
    if (CMTIME_IS_NUMERIC(pts) && pts.timescale > 0) {
        CMTime usTime = CMTimeConvertScale(pts, 1000000, kCMTimeRoundingMethod_Default);
        if (CMTIME_IS_NUMERIC(usTime) && usTime.value >= 0) {
            out->pts_us = (uint64_t)usTime.value;
        }
    }

    return true;
}

// ---------------------------------------------------------------------------
// Live ScreenCaptureKit + VideoToolbox session context (macOS 12.3+)
// ---------------------------------------------------------------------------

API_AVAILABLE(macos(12.3))
@interface SlMacosHwContext : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    pthread_mutex_t _callbackMutex;
    atomic_bool _stopped;
    atomic_bool _pendingKeyframe;
    atomic_bool _retainedIdrQueued;
    atomic_int _pendingEncodeJobs;
    SlMacosFrameCallback _frameCb;
    SlMacosErrorCallback _errCb;
    void *_userData;
    VTCompressionSessionRef _vtSession;
    CVPixelBufferRef _retainedBuffer;
    CMFormatDescriptionRef _lastFmtDesc;
    uint32_t _targetFps;
    uint64_t _startNs;
    uint64_t _lastSubmittedPtsUs;
    uint64_t _lastRetainedIdrNs;
    bool _hasSubmittedFrame;
}

@property (nonatomic, strong) SCStream *stream;
@property (nonatomic, strong) dispatch_queue_t captureQueue;
@property (nonatomic, strong) dispatch_queue_t encodeQueue;
@property (nonatomic, strong) NSLock *retainedLock;

- (void)emitErrorCode:(int32_t)code message:(const char *)msg;
- (void)encodePixelBuffer:(CVPixelBufferRef)pixelBuffer
                captureMs:(float)captureMs
            forceKeyframe:(bool)forceKeyframe;
- (void)runCoalescedRetainedIdrOnEncodeQueue;
@end

static void sl_vt_live_output_callback(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) API_AVAILABLE(macos(12.3));

static void sl_vt_live_output_callback(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    @autoreleasepool {
        SlFrameSubmitMeta *meta = (SlFrameSubmitMeta *)sourceFrameRefCon;
        uint64_t submitNs = 0;
        float captureMs = 0.0f;
        if (meta != NULL) {
            submitNs = meta->submit_ns;
            captureMs = meta->capture_ms;
            free(meta);
        }

        if (outputCallbackRefCon == NULL) {
            return;
        }
        SlMacosHwContext *ctx = (__bridge SlMacosHwContext *)outputCallbackRefCon;
        if (atomic_load_explicit(&ctx->_stopped, memory_order_acquire)) {
            return;
        }

        if (status != noErr) {
            char msg[128];
            snprintf(msg, sizeof(msg), "VideoToolbox output callback failed (OSStatus %d)", (int)status);
            [ctx emitErrorCode:SL_MACOS_ERR_ENCODER_FAILED message:msg];
            return;
        }
        if ((infoFlags & kVTEncodeInfo_FrameDropped) != 0) {
            [ctx emitErrorCode:SL_MACOS_ERR_FRAME_DROPPED
                       message:"VideoToolbox dropped encoded frame"];
            return;
        }

        uint64_t doneNs = sl_now_ns();
        float encodeMs = 0.0f;
        if (submitNs > 0 && doneNs >= submitNs) {
            encodeMs = (float)((double)(doneNs - submitNs) / 1000000.0);
        }

        SlExtractedSample extracted;
        char extractErr[192] = {0};
        if (!sl_extract_sample_buffer(
                sampleBuffer,
                &ctx->_lastFmtDesc,
                &extracted,
                extractErr,
                sizeof(extractErr))) {
            [ctx emitErrorCode:SL_MACOS_ERR_ENCODER_FAILED
                       message:(extractErr[0] != '\0'
                                    ? extractErr
                                    : "VideoToolbox sample extraction failed")];
            return;
        }

        pthread_mutex_lock(&ctx->_callbackMutex);
        if (!atomic_load_explicit(&ctx->_stopped, memory_order_acquire) && ctx->_frameCb != NULL) {
            ctx->_frameCb(
                ctx->_userData,
                extracted.payload,
                extracted.payload_len,
                extracted.avcc,
                extracted.avcc_len,
                extracted.nal_len_size,
                extracted.pts_us,
                extracted.is_keyframe,
                captureMs,
                encodeMs
            );
        }
        pthread_mutex_unlock(&ctx->_callbackMutex);

        sl_free_extracted_sample(&extracted);
    }
}

@implementation SlMacosHwContext

- (instancetype)initWithFrameCb:(SlMacosFrameCallback)frameCb
                          errCb:(SlMacosErrorCallback)errCb
                       userData:(void *)userData
                      targetFps:(uint32_t)targetFps {
    self = [super init];
    if (self != nil) {
        pthread_mutex_init(&_callbackMutex, NULL);
        atomic_init(&_stopped, false);
        atomic_init(&_pendingKeyframe, true);
        atomic_init(&_retainedIdrQueued, false);
        atomic_init(&_pendingEncodeJobs, 0);
        _frameCb = frameCb;
        _errCb = errCb;
        _userData = userData;
        _vtSession = NULL;
        _retainedBuffer = NULL;
        _lastFmtDesc = NULL;
        _targetFps = targetFps > 0 ? targetFps : 60U;
        _startNs = sl_now_ns();
        _lastSubmittedPtsUs = 0;
        _lastRetainedIdrNs = 0;
        _hasSubmittedFrame = false;
        _retainedLock = [[NSLock alloc] init];
        _captureQueue = dispatch_queue_create("com.screenlink.macos.sc.capture", DISPATCH_QUEUE_SERIAL);
        _encodeQueue = dispatch_queue_create("com.screenlink.macos.vt.encode", DISPATCH_QUEUE_SERIAL);
    }
    return self;
}

- (void)dealloc {
    if (_vtSession != NULL) {
        VTCompressionSessionInvalidate(_vtSession);
        CFRelease(_vtSession);
        _vtSession = NULL;
    }
    if (_lastFmtDesc != NULL) {
        CFRelease(_lastFmtDesc);
        _lastFmtDesc = NULL;
    }
    if (_retainedBuffer != NULL) {
        CFRelease(_retainedBuffer);
        _retainedBuffer = NULL;
    }
    pthread_mutex_destroy(&_callbackMutex);
}

- (void)emitErrorCode:(int32_t)code message:(const char *)msg {
    pthread_mutex_lock(&_callbackMutex);
    if (!atomic_load_explicit(&_stopped, memory_order_acquire) && _errCb != NULL) {
        _errCb(_userData, code, msg != NULL ? msg : "unknown macOS hardware capture error");
    }
    pthread_mutex_unlock(&_callbackMutex);
}

// Always runs on self.encodeQueue.
- (void)encodePixelBuffer:(CVPixelBufferRef)pixelBuffer
                captureMs:(float)captureMs
            forceKeyframe:(bool)forceKeyframe {
    if (atomic_load_explicit(&_stopped, memory_order_acquire) || _vtSession == NULL || pixelBuffer == NULL) {
        return;
    }

    bool pending = atomic_exchange_explicit(&_pendingKeyframe, false, memory_order_acq_rel);
    bool shouldForce = forceKeyframe || pending;

    NSDictionary *frameProps = nil;
    if (shouldForce) {
        frameProps = @{ (__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame : @YES };
    }

    uint64_t nowNs = sl_now_ns();
    uint64_t relUs = (nowNs >= _startNs) ? ((nowNs - _startNs) / 1000ULL) : 0ULL;
    if (_hasSubmittedFrame && relUs <= _lastSubmittedPtsUs) {
        relUs = _lastSubmittedPtsUs + 1ULL;
    }
    _lastSubmittedPtsUs = relUs;
    _hasSubmittedFrame = true;

    CMTime pts = CMTimeMake((int64_t)relUs, 1000000);
    CMTime duration = CMTimeMake(1, (int32_t)_targetFps);

    SlFrameSubmitMeta *meta = (SlFrameSubmitMeta *)malloc(sizeof(SlFrameSubmitMeta));
    if (meta != NULL) {
        meta->submit_ns = nowNs;
        meta->capture_ms = captureMs;
    }

    VTEncodeInfoFlags infoFlags = 0;
    OSStatus status = VTCompressionSessionEncodeFrame(
        _vtSession,
        pixelBuffer,
        pts,
        duration,
        (__bridge CFDictionaryRef)frameProps,
        meta,
        &infoFlags
    );
    if (status != noErr) {
        if (meta != NULL) {
            free(meta);
        }
        char msg[128];
        snprintf(msg, sizeof(msg), "VTCompressionSessionEncodeFrame failed (OSStatus %d)", (int)status);
        [self emitErrorCode:SL_MACOS_ERR_ENCODER_FAILED message:msg];
    }
}

// Always runs on self.encodeQueue.
- (void)runCoalescedRetainedIdrOnEncodeQueue {
    if (atomic_load_explicit(&_stopped, memory_order_acquire)) {
        atomic_store_explicit(&_retainedIdrQueued, false, memory_order_release);
        return;
    }
    // Skip if a newer live SCStream frame already satisfied the forced IDR request.
    if (!atomic_load_explicit(&_pendingKeyframe, memory_order_acquire)) {
        atomic_store_explicit(&_retainedIdrQueued, false, memory_order_release);
        return;
    }
    // Throttle retained-buffer IDR submits to >= 50 ms, but NEVER drop a pending request:
    // keep `_retainedIdrQueued == true` and schedule a single end-of-cooldown wakeup so an
    // idle/static desktop always delivers its recovery IDR unless a live IDR arrives first.
    uint64_t nowNs = sl_now_ns();
    if (_lastRetainedIdrNs > 0 &&
        nowNs >= _lastRetainedIdrNs &&
        (nowNs - _lastRetainedIdrNs) < 50000000ULL) {
        uint64_t remainingNs = 50000000ULL - (nowNs - _lastRetainedIdrNs);
        dispatch_after(
            dispatch_time(DISPATCH_TIME_NOW, (int64_t)remainingNs),
            self.encodeQueue,
            ^{
                [self runCoalescedRetainedIdrOnEncodeQueue];
            }
        );
        return;
    }

    atomic_store_explicit(&_retainedIdrQueued, false, memory_order_release);

    CVPixelBufferRef localBuf = NULL;
    [self.retainedLock lock];
    if (_retainedBuffer != NULL) {
        localBuf = (CVPixelBufferRef)CFRetain(_retainedBuffer);
    }
    [self.retainedLock unlock];

    if (localBuf != NULL) {
        _lastRetainedIdrNs = nowNs;
        [self encodePixelBuffer:localBuf captureMs:0.0f forceKeyframe:YES];
        CFRelease(localBuf);
    }
}

#pragma mark - SCStreamOutput

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    @autoreleasepool {
        if (type != SCStreamOutputTypeScreen ||
            atomic_load_explicit(&_stopped, memory_order_acquire)) {
            return;
        }
        if (sampleBuffer == NULL || !CMSampleBufferIsValid(sampleBuffer)) {
            return;
        }

        CFArrayRef attachmentsArray = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
        if (attachmentsArray == NULL || CFArrayGetCount(attachmentsArray) == 0) {
            return;
        }
        CFDictionaryRef attachments = (CFDictionaryRef)CFArrayGetValueAtIndex(attachmentsArray, 0);
        if (attachments == NULL) {
            return;
        }
        NSDictionary *dict = (__bridge NSDictionary *)attachments;
        NSNumber *statusNumber = dict[SCStreamFrameInfoStatus];
        if (statusNumber == nil || (SCFrameStatus)statusNumber.integerValue != SCFrameStatusComplete) {
            return;
        }

        CVImageBufferRef imageBuffer = CMSampleBufferGetImageBuffer(sampleBuffer);
        if (imageBuffer == NULL) {
            return;
        }
        CVPixelBufferRef pixelBuffer = (CVPixelBufferRef)imageBuffer;
        if (CVPixelBufferGetWidth(pixelBuffer) == 0 || CVPixelBufferGetHeight(pixelBuffer) == 0) {
            return;
        }

        float captureMs = 0.0f;
        CMTime scPts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
        CMTime hostNow = CMClockGetTime(CMClockGetHostTimeClock());
        if (CMTIME_IS_NUMERIC(scPts) && CMTIME_IS_NUMERIC(hostNow)) {
            double diffMs = CMTimeGetSeconds(CMTimeSubtract(hostNow, scPts)) * 1000.0;
            if (diffMs >= 0.0 && diffMs <= 250.0) {
                captureMs = (float)diffMs;
            }
        }

        // Update retained pixel buffer for instant static-desktop forced IDRs.
        CFRetain(pixelBuffer);
        [self.retainedLock lock];
        CVPixelBufferRef oldRetained = _retainedBuffer;
        _retainedBuffer = pixelBuffer;
        [self.retainedLock unlock];
        if (oldRetained != NULL) {
            CFRelease(oldRetained);
        }

        // Drop pre-encode capture frames cleanly if VideoToolbox already has >= 2 frames queued
        // on encodeQueue so SCStream's IOSurface pool never starves and latency never builds up.
        // Because this drops BEFORE VT encoding, the H.264 reference chain remains intact (no IDR needed).
        int queued = atomic_fetch_add_explicit(&_pendingEncodeJobs, 1, memory_order_acq_rel);
        if (queued >= 2) {
            atomic_fetch_sub_explicit(&_pendingEncodeJobs, 1, memory_order_acq_rel);
            return;
        }

        // Retain separately for async submission on the serial encode queue.
        CFRetain(pixelBuffer);
        dispatch_async(self.encodeQueue, ^{
            [self encodePixelBuffer:pixelBuffer captureMs:captureMs forceKeyframe:NO];
            CFRelease(pixelBuffer);
            atomic_fetch_sub_explicit(&self->_pendingEncodeJobs, 1, memory_order_acq_rel);
        });
    }
}

#pragma mark - SCStreamDelegate

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    @autoreleasepool {
        if (atomic_load_explicit(&_stopped, memory_order_acquire)) {
            return;
        }
        int32_t errCode = SL_MACOS_ERR_ENCODER_FAILED;
        if (error != nil && [error.domain isEqualToString:SCStreamErrorDomain]) {
            if (error.code == SCStreamErrorUserDeclined) {
                errCode = SL_MACOS_ERR_PERMISSION_DENIED;
            } else if (error.code == SCStreamErrorNoDisplayList ||
                       error.code == SCStreamErrorNoCaptureSource ||
                       error.code == -3821) {
                // -3821 = SCStreamErrorSystemStoppedStream (display topology / session change)
                errCode = SL_MACOS_ERR_DISPLAY_CHANGED;
            }
        }
        const char *desc = (error != nil && error.localizedDescription != nil)
            ? error.localizedDescription.UTF8String
            : "SCStream stopped unexpectedly";
        [self emitErrorCode:errCode message:desc];
    }
}

@end

// ---------------------------------------------------------------------------
// Exported C ABI functions
// ---------------------------------------------------------------------------

int32_t sl_macos_hw_probe_h264(void) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (NSClassFromString(@"SCStream") == nil) {
                return 0;
            }
            VTCompressionSessionRef session = NULL;
            OSStatus status = sl_create_hw_vt_session(1280, 720, NULL, NULL, &session);
            if (status != noErr || session == NULL) {
                if (session != NULL) {
                    VTCompressionSessionInvalidate(session);
                    CFRelease(session);
                }
                return 0;
            }
            (void)VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_RealTime,
                kCFBooleanTrue
            );
            OSStatus prepStatus = VTCompressionSessionPrepareToEncodeFrames(session);
            if (prepStatus == noErr) {
                prepStatus = sl_verify_vt_using_hardware(session);
            }
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
            return (prepStatus == noErr) ? 1 : 0;
        }
        return 0;
    }
}

void *sl_macos_hw_start(
    uint32_t display_id,
    uint16_t width,
    uint16_t height,
    uint32_t target_fps,
    uint32_t bitrate_bps,
    uint8_t profile_idc,
    SlMacosFrameCallback frame_cb,
    SlMacosErrorCallback err_cb,
    void *user_data,
    int32_t *out_err_code,
    char *err_buf,
    size_t err_buf_len
) {
    @autoreleasepool {
        if (out_err_code != NULL) {
            *out_err_code = SL_MACOS_ERR_NONE;
        }
        if (err_buf != NULL && err_buf_len > 0) {
            err_buf[0] = '\0';
        }

        if (frame_cb == NULL) {
            if (out_err_code != NULL) *out_err_code = SL_MACOS_ERR_ENCODER_FAILED;
            sl_write_err(err_buf, err_buf_len, "null frame callback");
            return NULL;
        }

        if (@available(macOS 12.3, *)) {
            if (NSClassFromString(@"SCStream") == nil) {
                if (out_err_code != NULL) *out_err_code = SL_MACOS_ERR_UNSUPPORTED;
                sl_write_err(err_buf, err_buf_len, "ScreenCaptureKit SCStream class unavailable");
                return NULL;
            }

            if (!CGPreflightScreenCaptureAccess()) {
                if (out_err_code != NULL) *out_err_code = SL_MACOS_ERR_PERMISSION_DENIED;
                sl_write_err(
                    err_buf,
                    err_buf_len,
                    "macOS Screen Recording permission is not granted"
                );
                return NULL;
            }

            uint16_t codedW = (uint16_t)(width & (uint16_t)~1U);
            uint16_t codedH = (uint16_t)(height & (uint16_t)~1U);
            if (codedW < 16U) codedW = 16U;
            if (codedH < 16U) codedH = 16U;
            uint32_t fps = target_fps > 0 ? target_fps : 60U;

            // 1. Query SCShareableContent with a bounded 5 s semaphore wait.
            dispatch_semaphore_t contentSem = dispatch_semaphore_create(0);
            __block SCShareableContent *fetchedContent = nil;
            __block NSError *fetchedError = nil;
            [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                                       onScreenWindowsOnly:YES
                                                         completionHandler:^(SCShareableContent *content, NSError *error) {
                fetchedContent = content;
                fetchedError = error;
                dispatch_semaphore_signal(contentSem);
            }];

            long waitRes = dispatch_semaphore_wait(
                contentSem,
                dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5LL * NSEC_PER_SEC))
            );
            if (waitRes != 0) {
                if (out_err_code != NULL) *out_err_code = SL_MACOS_ERR_ENCODER_FAILED;
                sl_write_err(err_buf, err_buf_len, "timed out querying SCShareableContent");
                return NULL;
            }
            if (fetchedError != nil || fetchedContent == nil) {
                bool isPerm = (fetchedError != nil &&
                               [fetchedError.domain isEqualToString:SCStreamErrorDomain] &&
                               fetchedError.code == SCStreamErrorUserDeclined);
                if (out_err_code != NULL) {
                    *out_err_code = isPerm
                        ? SL_MACOS_ERR_PERMISSION_DENIED
                        : SL_MACOS_ERR_ENCODER_FAILED;
                }
                const char *desc = (fetchedError != nil && fetchedError.localizedDescription != nil)
                    ? fetchedError.localizedDescription.UTF8String
                    : "SCShareableContent returned nil";
                sl_write_err(err_buf, err_buf_len, desc);
                return NULL;
            }

            SCDisplay *targetDisplay = nil;
            if (display_id == 0) {
                CGDirectDisplayID mainId = CGMainDisplayID();
                for (SCDisplay *disp in fetchedContent.displays) {
                    if (disp.displayID == mainId) {
                        targetDisplay = disp;
                        break;
                    }
                }
                if (targetDisplay == nil) {
                    targetDisplay = fetchedContent.displays.firstObject;
                }
            } else {
                for (SCDisplay *disp in fetchedContent.displays) {
                    if (disp.displayID == (CGDirectDisplayID)display_id) {
                        targetDisplay = disp;
                        break;
                    }
                }
            }

            if (targetDisplay == nil) {
                if (out_err_code != NULL) *out_err_code = SL_MACOS_ERR_DISPLAY_CHANGED;
                sl_write_err(err_buf, err_buf_len, "requested display not found in SCShareableContent");
                return NULL;
            }

            // 2. Create context and hardware VideoToolbox compression session.
            SlMacosHwContext *context = [[SlMacosHwContext alloc] initWithFrameCb:frame_cb
                                                                            errCb:err_cb
                                                                         userData:user_data
                                                                        targetFps:fps];
            if (context == nil) {
                if (out_err_code != NULL) *out_err_code = SL_MACOS_ERR_ENCODER_FAILED;
                sl_write_err(err_buf, err_buf_len, "failed to allocate SlMacosHwContext");
                return NULL;
            }

            VTCompressionSessionRef vtSession = NULL;
            OSStatus vtStatus = sl_create_hw_vt_session(
                (int32_t)codedW,
                (int32_t)codedH,
                sl_vt_live_output_callback,
                (__bridge void *)context,
                &vtSession
            );
            if (vtStatus != noErr || vtSession == NULL) {
                if (vtSession != NULL) {
                    VTCompressionSessionInvalidate(vtSession);
                    CFRelease(vtSession);
                }
                if (out_err_code != NULL) {
                    *out_err_code = (vtStatus == kVTCouldNotFindVideoEncoderErr)
                        ? SL_MACOS_ERR_UNSUPPORTED
                        : SL_MACOS_ERR_ENCODER_FAILED;
                }
                char msg[128];
                snprintf(msg, sizeof(msg), "VTCompressionSessionCreate failed (OSStatus %d)", (int)vtStatus);
                sl_write_err(err_buf, err_buf_len, msg);
                return NULL;
            }
            context->_vtSession = vtSession;

            OSStatus cfgStatus = sl_configure_vt_session(vtSession, fps, bitrate_bps, profile_idc);
            if (cfgStatus != noErr) {
                if (out_err_code != NULL) {
                    *out_err_code = (cfgStatus == kVTCouldNotFindVideoEncoderErr)
                        ? SL_MACOS_ERR_UNSUPPORTED
                        : SL_MACOS_ERR_ENCODER_FAILED;
                }
                char msg[128];
                snprintf(
                    msg,
                    sizeof(msg),
                    "VideoToolbox session configuration failed (OSStatus %d)",
                    (int)cfgStatus
                );
                sl_write_err(err_buf, err_buf_len, msg);
                return NULL;
            }

            // 3. Configure and start SCStream.
            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:targetDisplay
                                                              excludingWindows:@[]];
            SCStreamConfiguration *streamConfig = [[SCStreamConfiguration alloc] init];
            streamConfig.width = (size_t)codedW;
            streamConfig.height = (size_t)codedH;
            streamConfig.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
            streamConfig.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);
            // Use 8 IOSurface buffers so _retainedBuffer + in-flight VideoToolbox frames
            // never starve ScreenCaptureKit at 2.5K/3K/4K resolutions.
            streamConfig.queueDepth = 8;
            streamConfig.showsCursor = YES;
            if (@available(macOS 13.0, *)) {
                streamConfig.capturesAudio = NO;
            }

            SCStream *stream = [[SCStream alloc] initWithFilter:filter
                                                  configuration:streamConfig
                                                       delegate:context];
            if (stream == nil) {
                if (out_err_code != NULL) *out_err_code = SL_MACOS_ERR_ENCODER_FAILED;
                sl_write_err(err_buf, err_buf_len, "failed to create SCStream");
                return NULL;
            }

            NSError *addOutErr = nil;
            BOOL added = [stream addStreamOutput:context
                                            type:SCStreamOutputTypeScreen
                              sampleHandlerQueue:context.captureQueue
                                           error:&addOutErr];
            if (!added) {
                if (out_err_code != NULL) *out_err_code = SL_MACOS_ERR_ENCODER_FAILED;
                const char *desc = (addOutErr != nil && addOutErr.localizedDescription != nil)
                    ? addOutErr.localizedDescription.UTF8String
                    : "SCStream addStreamOutput failed";
                sl_write_err(err_buf, err_buf_len, desc);
                return NULL;
            }

            context.stream = stream;

            dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
            __block NSError *startError = nil;
            [stream startCaptureWithCompletionHandler:^(NSError *error) {
                startError = error;
                dispatch_semaphore_signal(startSem);
            }];

            long startWait = dispatch_semaphore_wait(
                startSem,
                dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5LL * NSEC_PER_SEC))
            );
            if (startWait != 0 || startError != nil) {
                pthread_mutex_lock(&context->_callbackMutex);
                atomic_store_explicit(&context->_stopped, true, memory_order_seq_cst);
                context->_frameCb = NULL;
                context->_errCb = NULL;
                context->_userData = NULL;
                pthread_mutex_unlock(&context->_callbackMutex);

                if (startWait != 0) {
                    [stream stopCaptureWithCompletionHandler:^(NSError *stopErr) {
                        (void)stopErr;
                    }];
                }
                [stream removeStreamOutput:context type:SCStreamOutputTypeScreen error:nil];
                context.stream = nil;
                dispatch_sync(context.captureQueue, ^{});
                dispatch_sync(context.encodeQueue, ^{
                    if (context->_vtSession != NULL) {
                        VTCompressionSessionInvalidate(context->_vtSession);
                        CFRelease(context->_vtSession);
                        context->_vtSession = NULL;
                    }
                    if (context->_lastFmtDesc != NULL) {
                        CFRelease(context->_lastFmtDesc);
                        context->_lastFmtDesc = NULL;
                    }
                });

                bool isPerm = (startWait == 0 &&
                               startError != nil &&
                               [startError.domain isEqualToString:SCStreamErrorDomain] &&
                               startError.code == SCStreamErrorUserDeclined);
                if (out_err_code != NULL) {
                    *out_err_code = isPerm
                        ? SL_MACOS_ERR_PERMISSION_DENIED
                        : SL_MACOS_ERR_ENCODER_FAILED;
                }
                if (startWait != 0) {
                    sl_write_err(err_buf, err_buf_len, "timed out starting SCStream capture");
                } else {
                    const char *desc = (startError.localizedDescription != nil)
                        ? startError.localizedDescription.UTF8String
                        : "SCStream startCapture failed";
                    sl_write_err(err_buf, err_buf_len, desc);
                }
                return NULL;
            }

            return (__bridge_retained void *)context;
        }

        if (out_err_code != NULL) *out_err_code = SL_MACOS_ERR_UNSUPPORTED;
        sl_write_err(err_buf, err_buf_len, "ScreenCaptureKit requires macOS 12.3 or later");
        return NULL;
    }
}

void sl_macos_hw_mark_next_keyframe(void *ctx) {
    if (ctx == NULL) {
        return;
    }
    if (@available(macOS 12.3, *)) {
        SlMacosHwContext *context = (__bridge SlMacosHwContext *)ctx;
        if (atomic_load_explicit(&context->_stopped, memory_order_acquire)) {
            return;
        }
        atomic_store_explicit(&context->_pendingKeyframe, true, memory_order_release);
    }
}

int32_t sl_macos_hw_force_keyframe(void *ctx) {
    if (ctx == NULL) {
        return -1;
    }
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            SlMacosHwContext *context = (__bridge SlMacosHwContext *)ctx;
            if (atomic_load_explicit(&context->_stopped, memory_order_acquire)) {
                return -1;
            }
            atomic_store_explicit(&context->_pendingKeyframe, true, memory_order_release);

            // Coalesce concurrent retained-IDR dispatches so repeated requests cannot stack on
            // encodeQueue or spin VideoToolbox when downstream is backpressured.
            if (atomic_exchange_explicit(&context->_retainedIdrQueued, true, memory_order_acq_rel)) {
                return 0;
            }

            // Async dispatch prevents any deadlock if invoked from inside a VT output callback
            // while stop() is synchronizing.
            dispatch_async(context.encodeQueue, ^{
                [context runCoalescedRetainedIdrOnEncodeQueue];
            });
            return 0;
        }
        return -1;
    }
}

int32_t sl_macos_hw_update_bitrate(void *ctx, uint32_t bitrate_bps) {
    if (ctx == NULL) {
        return -1;
    }
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            SlMacosHwContext *context = (__bridge SlMacosHwContext *)ctx;
            if (atomic_load_explicit(&context->_stopped, memory_order_acquire)) {
                return -1;
            }
            dispatch_async(context.encodeQueue, ^{
                if (atomic_load_explicit(&context->_stopped, memory_order_acquire) ||
                    context->_vtSession == NULL) {
                    return;
                }
                (void)sl_apply_bitrate_properties(context->_vtSession, bitrate_bps);
            });
            return 0;
        }
        return -1;
    }
}

void sl_macos_hw_stop(void *ctx) {
    if (ctx == NULL) {
        return;
    }
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            SlMacosHwContext *context = (__bridge_transfer SlMacosHwContext *)ctx;

            // Atomically quiesce callbacks first so no Rust user_data is touched after this lock.
            pthread_mutex_lock(&context->_callbackMutex);
            atomic_store_explicit(&context->_stopped, true, memory_order_seq_cst);
            context->_frameCb = NULL;
            context->_errCb = NULL;
            context->_userData = NULL;
            pthread_mutex_unlock(&context->_callbackMutex);

            SCStream *stream = context.stream;
            if (stream != nil) {
                dispatch_semaphore_t stopSem = dispatch_semaphore_create(0);
                [stream stopCaptureWithCompletionHandler:^(NSError *error) {
                    (void)error;
                    dispatch_semaphore_signal(stopSem);
                }];
                (void)dispatch_semaphore_wait(
                    stopSem,
                    dispatch_time(DISPATCH_TIME_NOW, (int64_t)(3LL * NSEC_PER_SEC))
                );
                [stream removeStreamOutput:context type:SCStreamOutputTypeScreen error:nil];
                context.stream = nil;
            }

            // Drain any in-flight SCStream delegate callbacks before flushing VideoToolbox.
            dispatch_sync(context.captureQueue, ^{});

            // Flush, invalidate, and release the VideoToolbox session on the serial encode queue.
            dispatch_sync(context.encodeQueue, ^{
                if (context->_vtSession != NULL) {
                    VTCompressionSessionCompleteFrames(context->_vtSession, kCMTimeInvalid);
                    VTCompressionSessionInvalidate(context->_vtSession);
                    CFRelease(context->_vtSession);
                    context->_vtSession = NULL;
                }
                if (context->_lastFmtDesc != NULL) {
                    CFRelease(context->_lastFmtDesc);
                    context->_lastFmtDesc = NULL;
                }
            });

            [context.retainedLock lock];
            CVPixelBufferRef buf = context->_retainedBuffer;
            context->_retainedBuffer = NULL;
            [context.retainedLock unlock];
            if (buf != NULL) {
                CFRelease(buf);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Offline VideoToolbox NV12 synthetic smoke helper (no Screen Recording TCC)
// ---------------------------------------------------------------------------

typedef struct {
    SlMacosFrameCallback frame_cb;
    void *user_data;
    CMFormatDescriptionRef last_fmt_desc;
    OSStatus callback_error;
} SlSmokeContext;

static void sl_vt_smoke_output_callback(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    @autoreleasepool {
        SlFrameSubmitMeta *meta = (SlFrameSubmitMeta *)sourceFrameRefCon;
        uint64_t submitNs = 0;
        if (meta != NULL) {
            submitNs = meta->submit_ns;
            free(meta);
        }

        if (outputCallbackRefCon == NULL) {
            return;
        }
        SlSmokeContext *smoke = (SlSmokeContext *)outputCallbackRefCon;
        if (status != noErr) {
            if (smoke->callback_error == noErr) {
                smoke->callback_error = status;
            }
            return;
        }
        if ((infoFlags & kVTEncodeInfo_FrameDropped) != 0) {
            return;
        }

        uint64_t doneNs = sl_now_ns();
        float encodeMs = 0.0f;
        if (submitNs > 0 && doneNs >= submitNs) {
            encodeMs = (float)((double)(doneNs - submitNs) / 1000000.0);
        }

        SlExtractedSample extracted;
        if (!sl_extract_sample_buffer(sampleBuffer, &smoke->last_fmt_desc, &extracted, NULL, 0)) {
            if (smoke->callback_error == noErr) {
                smoke->callback_error = kVTVideoEncoderMalfunctionErr;
            }
            return;
        }

        if (smoke->frame_cb != NULL) {
            smoke->frame_cb(
                smoke->user_data,
                extracted.payload,
                extracted.payload_len,
                extracted.avcc,
                extracted.avcc_len,
                extracted.nal_len_size,
                extracted.pts_us,
                extracted.is_keyframe,
                0.0f,
                encodeMs
            );
        }

        sl_free_extracted_sample(&extracted);
    }
}

int32_t sl_macos_hw_encode_synthetic_smoke(
    uint16_t width,
    uint16_t height,
    uint32_t target_fps,
    uint8_t profile_idc,
    SlMacosFrameCallback frame_cb,
    void *user_data
) {
    @autoreleasepool {
        if (frame_cb == NULL) {
            return -1;
        }
        uint16_t codedW = (uint16_t)(width & (uint16_t)~1U);
        uint16_t codedH = (uint16_t)(height & (uint16_t)~1U);
        if (codedW < 16U) codedW = 16U;
        if (codedH < 16U) codedH = 16U;
        uint32_t fps = target_fps > 0 ? target_fps : 60U;

        SlSmokeContext smoke;
        memset(&smoke, 0, sizeof(smoke));
        smoke.frame_cb = frame_cb;
        smoke.user_data = user_data;
        smoke.last_fmt_desc = NULL;
        smoke.callback_error = noErr;

        VTCompressionSessionRef session = NULL;
        OSStatus status = sl_create_hw_vt_session(
            (int32_t)codedW,
            (int32_t)codedH,
            sl_vt_smoke_output_callback,
            &smoke,
            &session
        );
        if (status != noErr || session == NULL) {
            if (session != NULL) {
                VTCompressionSessionInvalidate(session);
                CFRelease(session);
            }
            return (int32_t)(status != noErr ? status : -2);
        }

        status = sl_configure_vt_session(session, fps, 12000000U, profile_idc);
        if (status != noErr) {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
            return (int32_t)status;
        }

        NSDictionary *pbAttrs = @{
            (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey :
                @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
            (__bridge NSString *)kCVPixelBufferWidthKey : @(codedW),
            (__bridge NSString *)kCVPixelBufferHeightKey : @(codedH),
            (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{},
        };

        CVPixelBufferPoolRef pool = NULL;
        CVReturn poolRet = CVPixelBufferPoolCreate(
            kCFAllocatorDefault,
            NULL,
            (__bridge CFDictionaryRef)pbAttrs,
            &pool
        );
        if (poolRet != kCVReturnSuccess || pool == NULL) {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
            return (int32_t)(poolRet != kCVReturnSuccess ? poolRet : -3);
        }

        OSStatus loopStatus = noErr;
        const int totalFrames = 6;
        for (int i = 0; i < totalFrames; i++) {
            CVPixelBufferRef pb = NULL;
            CVReturn pbRet = CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &pb);
            if (pbRet != kCVReturnSuccess || pb == NULL) {
                loopStatus = (OSStatus)pbRet;
                break;
            }

            CVReturn lockRet = CVPixelBufferLockBaseAddress(pb, 0);
            if (lockRet != kCVReturnSuccess) {
                CFRelease(pb);
                loopStatus = (OSStatus)lockRet;
                break;
            }
            uint8_t *yBase = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            size_t yBpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            size_t yW = CVPixelBufferGetWidthOfPlane(pb, 0);
            size_t yH = CVPixelBufferGetHeightOfPlane(pb, 0);
            if (yBase != NULL && yBpr >= yW) {
                for (size_t row = 0; row < yH; row++) {
                    uint8_t val = (uint8_t)(16U + ((row + (size_t)(i * 29)) % 210U));
                    memset(yBase + row * yBpr, val, yW);
                }
            }

            uint8_t *uvBase = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            size_t uvBpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            size_t uvWBytes = CVPixelBufferGetWidthOfPlane(pb, 1) * 2U;
            size_t uvH = CVPixelBufferGetHeightOfPlane(pb, 1);
            if (uvBase != NULL && uvBpr >= uvWBytes) {
                uint8_t cb = (uint8_t)(96 + i * 10);
                uint8_t cr = (uint8_t)(160 - i * 10);
                for (size_t row = 0; row < uvH; row++) {
                    uint8_t *dst = uvBase + row * uvBpr;
                    for (size_t col = 0; col + 1 < uvWBytes; col += 2) {
                        dst[col] = cb;
                        dst[col + 1] = cr;
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(pb, 0);

            NSDictionary *frameProps = nil;
            if (i == 0 || i == 3) {
                frameProps = @{
                    (__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame : @YES,
                };
            }

            int64_t ptsUs = ((int64_t)i * 1000000LL) / (int64_t)fps;
            CMTime pts = CMTimeMake(ptsUs, 1000000);
            CMTime duration = CMTimeMake(1, (int32_t)fps);

            SlFrameSubmitMeta *meta = (SlFrameSubmitMeta *)malloc(sizeof(SlFrameSubmitMeta));
            if (meta != NULL) {
                meta->submit_ns = sl_now_ns();
                meta->capture_ms = 0.0f;
            }

            OSStatus encStatus = VTCompressionSessionEncodeFrame(
                session,
                pb,
                pts,
                duration,
                (__bridge CFDictionaryRef)frameProps,
                meta,
                NULL
            );
            CFRelease(pb);
            if (encStatus != noErr) {
                if (meta != NULL) {
                    free(meta);
                }
                loopStatus = encStatus;
                break;
            }
        }

        OSStatus flushStatus = VTCompressionSessionCompleteFrames(session, kCMTimeInvalid);
        VTCompressionSessionInvalidate(session);
        CFRelease(session);
        CVPixelBufferPoolRelease(pool);

        if (smoke.last_fmt_desc != NULL) {
            CFRelease(smoke.last_fmt_desc);
            smoke.last_fmt_desc = NULL;
        }

        if (loopStatus != noErr) {
            return (int32_t)loopStatus;
        }
        if (flushStatus != noErr) {
            return (int32_t)flushStatus;
        }
        if (smoke.callback_error != noErr) {
            return (int32_t)smoke.callback_error;
        }
        return 0;
    }
}

void *sl_macos_hw_start_synthetic_retained_session(
    uint16_t width,
    uint16_t height,
    uint32_t target_fps,
    uint8_t profile_idc,
    SlMacosFrameCallback frame_cb,
    SlMacosErrorCallback err_cb,
    void *user_data
) {
    @autoreleasepool {
        if (frame_cb == NULL) {
            return NULL;
        }
        if (@available(macOS 12.3, *)) {
            uint16_t codedW = (uint16_t)(width & (uint16_t)~1U);
            uint16_t codedH = (uint16_t)(height & (uint16_t)~1U);
            if (codedW < 16U) codedW = 16U;
            if (codedH < 16U) codedH = 16U;
            uint32_t fps = target_fps > 0 ? target_fps : 60U;

            SlMacosHwContext *context = [[SlMacosHwContext alloc] initWithFrameCb:frame_cb
                                                                            errCb:err_cb
                                                                         userData:user_data
                                                                        targetFps:fps];
            if (context == nil) {
                return NULL;
            }

            VTCompressionSessionRef vtSession = NULL;
            OSStatus vtStatus = sl_create_hw_vt_session(
                (int32_t)codedW,
                (int32_t)codedH,
                sl_vt_live_output_callback,
                (__bridge void *)context,
                &vtSession
            );
            if (vtStatus != noErr || vtSession == NULL) {
                if (vtSession != NULL) {
                    VTCompressionSessionInvalidate(vtSession);
                    CFRelease(vtSession);
                }
                return NULL;
            }
            context->_vtSession = vtSession;

            OSStatus cfgStatus = sl_configure_vt_session(vtSession, fps, 12000000U, profile_idc);
            if (cfgStatus != noErr) {
                return NULL;
            }

            NSDictionary *pbAttrs = @{
                (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey :
                    @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
                (__bridge NSString *)kCVPixelBufferWidthKey : @(codedW),
                (__bridge NSString *)kCVPixelBufferHeightKey : @(codedH),
                (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{},
            };
            CVPixelBufferRef pb = NULL;
            CVReturn pbRet = CVPixelBufferCreate(
                kCFAllocatorDefault,
                codedW,
                codedH,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                (__bridge CFDictionaryRef)pbAttrs,
                &pb
            );
            if (pbRet != kCVReturnSuccess || pb == NULL) {
                return NULL;
            }
            if (CVPixelBufferLockBaseAddress(pb, 0) == kCVReturnSuccess) {
                uint8_t *yBase = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
                size_t yBpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                size_t yH = CVPixelBufferGetHeightOfPlane(pb, 0);
                if (yBase != NULL) {
                    memset(yBase, 0x60, yBpr * yH);
                }
                uint8_t *uvBase = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
                size_t uvBpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
                size_t uvH = CVPixelBufferGetHeightOfPlane(pb, 1);
                if (uvBase != NULL) {
                    memset(uvBase, 0x80, uvBpr * uvH);
                }
                CVPixelBufferUnlockBaseAddress(pb, 0);
            }

            [context.retainedLock lock];
            context->_retainedBuffer = pb;
            [context.retainedLock unlock];

            return (__bridge_retained void *)context;
        }
        return NULL;
    }
}
