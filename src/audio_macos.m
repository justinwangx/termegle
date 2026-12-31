// Native macOS CoreAudio VoiceProcessingIO bridge (hardware AEC, noise suppression, AGC, 16 kHz SRC,
// plus live default-device hot-plugging for AirPods / USB headsets).
#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreAudio/CoreAudio.h>
#import <stdatomic.h>
#import <stdlib.h>
#import <string.h>

typedef void (*tg_audio_capture_cb)(void *ctx, const float *samples, uint32_t count);
typedef void (*tg_audio_render_cb)(void *ctx, float *samples, uint32_t count);

#define TG_VPIO_SCRATCH_FRAMES 8192

typedef struct {
    AudioComponentInstance unit;
    tg_audio_capture_cb capture_cb;
    tg_audio_render_cb render_cb;
    void *user_ctx;
    float *scratch;
    atomic_bool device_changed;
} TgVpio;

bool tg_mic_denied(void) {
    @autoreleasepool {
        AVAuthorizationStatus st = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        return st == AVAuthorizationStatusDenied || st == AVAuthorizationStatusRestricted;
    }
}

static OSStatus vpio_device_listener(
    AudioObjectID inObjectID,
    UInt32 inNumberAddresses,
    const AudioObjectPropertyAddress inAddresses[],
    void *inClientData
) {
    (void)inObjectID;
    (void)inNumberAddresses;
    (void)inAddresses;
    TgVpio *v = (TgVpio *)inClientData;
    if (v) {
        atomic_store(&v->device_changed, true);
    }
    return noErr;
}

static OSStatus vpio_render_cb(
    void *inRefCon,
    AudioUnitRenderActionFlags *ioActionFlags,
    const AudioTimeStamp *inTimeStamp,
    UInt32 inBusNumber,
    UInt32 inNumberFrames,
    AudioBufferList *ioData
) {
    (void)ioActionFlags;
    (void)inTimeStamp;
    (void)inBusNumber;
    TgVpio *v = (TgVpio *)inRefCon;
    if (!ioData || ioData->mNumberBuffers == 0) return noErr;
    float *out = (float *)ioData->mBuffers[0].mData;
    if (!out) return noErr;

    if (v->render_cb) {
        v->render_cb(v->user_ctx, out, inNumberFrames);
    } else {
        memset(out, 0, inNumberFrames * sizeof(float));
    }
    return noErr;
}

static OSStatus vpio_input_cb(
    void *inRefCon,
    AudioUnitRenderActionFlags *ioActionFlags,
    const AudioTimeStamp *inTimeStamp,
    UInt32 inBusNumber,
    UInt32 inNumberFrames,
    AudioBufferList *ioData
) {
    (void)ioData;
    TgVpio *v = (TgVpio *)inRefCon;
    if (inNumberFrames == 0 || inNumberFrames > TG_VPIO_SCRATCH_FRAMES) return noErr;

    AudioBufferList abl;
    abl.mNumberBuffers = 1;
    abl.mBuffers[0].mNumberChannels = 1;
    abl.mBuffers[0].mDataByteSize = inNumberFrames * sizeof(float);
    abl.mBuffers[0].mData = v->scratch;

    OSStatus status = AudioUnitRender(
        v->unit,
        ioActionFlags,
        inTimeStamp,
        inBusNumber,
        inNumberFrames,
        &abl
    );
    if (status == noErr && v->capture_cb) {
        v->capture_cb(v->user_ctx, v->scratch, inNumberFrames);
    }
    return noErr;
}

void *tg_vpio_start(
    double sample_rate,
    tg_audio_capture_cb capture_cb,
    tg_audio_render_cb render_cb,
    void *user_ctx
) {
    AudioComponentDescription desc;
    memset(&desc, 0, sizeof(desc));
    desc.componentType = kAudioUnitType_Output;
    desc.componentSubType = kAudioUnitSubType_VoiceProcessingIO;
    desc.componentManufacturer = kAudioUnitManufacturer_Apple;

    AudioComponent comp = AudioComponentFindNext(NULL, &desc);
    if (!comp) return NULL;

    AudioComponentInstance unit = NULL;
    if (AudioComponentInstanceNew(comp, &unit) != noErr || !unit) {
        return NULL;
    }

    UInt32 enable = 1;
    if (AudioUnitSetProperty(unit, kAudioOutputUnitProperty_EnableIO,
                             kAudioUnitScope_Input, 1, &enable, sizeof(enable)) != noErr) {
        AudioComponentInstanceDispose(unit);
        return NULL;
    }
    if (AudioUnitSetProperty(unit, kAudioOutputUnitProperty_EnableIO,
                             kAudioUnitScope_Output, 0, &enable, sizeof(enable)) != noErr) {
        AudioComponentInstanceDispose(unit);
        return NULL;
    }

    // Enable hardware Acoustic Echo Cancellation (AEC), noise suppression, and Automatic Gain Control.
    UInt32 bypass = 0;
    AudioUnitSetProperty(unit, kAUVoiceIOProperty_BypassVoiceProcessing,
                         kAudioUnitScope_Global, 0, &bypass, sizeof(bypass));
    UInt32 agc = 1;
    AudioUnitSetProperty(unit, kAUVoiceIOProperty_VoiceProcessingEnableAGC,
                         kAudioUnitScope_Global, 0, &agc, sizeof(agc));

    // Request mono 32-bit float at the target voice sample rate (16 kHz); CoreAudio handles high-quality SRC.
    AudioStreamBasicDescription fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.mSampleRate = sample_rate;
    fmt.mFormatID = kAudioFormatLinearPCM;
    fmt.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
    fmt.mBytesPerPacket = sizeof(float);
    fmt.mFramesPerPacket = 1;
    fmt.mBytesPerFrame = sizeof(float);
    fmt.mChannelsPerFrame = 1;
    fmt.mBitsPerChannel = 32;

    if (AudioUnitSetProperty(unit, kAudioUnitProperty_StreamFormat,
                             kAudioUnitScope_Output, 1, &fmt, sizeof(fmt)) != noErr ||
        AudioUnitSetProperty(unit, kAudioUnitProperty_StreamFormat,
                             kAudioUnitScope_Input, 0, &fmt, sizeof(fmt)) != noErr) {
        AudioComponentInstanceDispose(unit);
        return NULL;
    }

    TgVpio *v = (TgVpio *)calloc(1, sizeof(TgVpio));
    if (!v) {
        AudioComponentInstanceDispose(unit);
        return NULL;
    }
    v->scratch = (float *)calloc(TG_VPIO_SCRATCH_FRAMES, sizeof(float));
    if (!v->scratch) {
        free(v);
        AudioComponentInstanceDispose(unit);
        return NULL;
    }
    v->unit = unit;
    v->capture_cb = capture_cb;
    v->render_cb = render_cb;
    v->user_ctx = user_ctx;

    AURenderCallbackStruct render_struct = { vpio_render_cb, v };
    if (AudioUnitSetProperty(unit, kAudioUnitProperty_SetRenderCallback,
                             kAudioUnitScope_Input, 0, &render_struct, sizeof(render_struct)) != noErr) {
        free(v->scratch);
        free(v);
        AudioComponentInstanceDispose(unit);
        return NULL;
    }

    AURenderCallbackStruct input_struct = { vpio_input_cb, v };
    if (AudioUnitSetProperty(unit, kAudioOutputUnitProperty_SetInputCallback,
                             kAudioUnitScope_Global, 0, &input_struct, sizeof(input_struct)) != noErr) {
        free(v->scratch);
        free(v);
        AudioComponentInstanceDispose(unit);
        return NULL;
    }

    if (AudioUnitInitialize(unit) != noErr) {
        free(v->scratch);
        free(v);
        AudioComponentInstanceDispose(unit);
        return NULL;
    }

    if (AudioOutputUnitStart(unit) != noErr) {
        AudioUnitUninitialize(unit);
        free(v->scratch);
        free(v);
        AudioComponentInstanceDispose(unit);
        return NULL;
    }

    // Watch for AirPods / USB headset hot-plugging on default input & output devices.
    atomic_store(&v->device_changed, false);
    AudioObjectPropertyAddress in_addr = {
        kAudioHardwarePropertyDefaultInputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectPropertyAddress out_addr = {
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectAddPropertyListener(kAudioObjectSystemObject, &in_addr, vpio_device_listener, v);
    AudioObjectAddPropertyListener(kAudioObjectSystemObject, &out_addr, vpio_device_listener, v);

    return v;
}

void tg_vpio_poll_device_change(void *handle) {
    if (!handle) return;
    TgVpio *v = (TgVpio *)handle;
    if (!atomic_exchange(&v->device_changed, false)) return;
    AudioOutputUnitStop(v->unit);
    AudioUnitUninitialize(v->unit);
    if (AudioUnitInitialize(v->unit) == noErr) {
        AudioOutputUnitStart(v->unit);
    }
}

void tg_vpio_stop(void *handle) {
    if (!handle) return;
    TgVpio *v = (TgVpio *)handle;
    AudioObjectPropertyAddress in_addr = {
        kAudioHardwarePropertyDefaultInputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectPropertyAddress out_addr = {
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &in_addr, vpio_device_listener, v);
    AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &out_addr, vpio_device_listener, v);
    AudioOutputUnitStop(v->unit);
    AudioUnitUninitialize(v->unit);
    AudioComponentInstanceDispose(v->unit);
    free(v->scratch);
    free(v);
}
