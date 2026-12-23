/*
 * ioreport_bridge.c — C shim for IOReport private framework.
 *
 * IOReport is the private IOKit API used internally by powermetrics.
 * This bridge subscribes to CPU and GPU active residency channels.
 *
 * IOReportIterate uses Objective-C blocks, which cannot be created
 * directly in Rust. This bridge wraps it with a plain C callback.
 *
 * Linking: -lIOReport (/usr/lib/libIOReport.dylib) + CoreFoundation.
 *
 * References:
 *   - asitop (open source, Python): github.com/tlkh/asitop
 *   - Stats.app (open source, Swift): github.com/exelban/stats
 *   - XNU source: powermetrics uses the same API set
 */

#include <CoreFoundation/CoreFoundation.h>
#include <stdint.h>
#include <string.h>

/* ── IOReport opaque types ─────────────────────────────────────────────────── */

typedef void *IOReportSampleRef;
typedef void *IOReportSubscriptionRef;

/* ── IOReport function declarations (from /usr/lib/libIOReport.dylib) ──────── */

extern IOReportSubscriptionRef IOReportCreateSubscription(
    void *ctx,
    CFMutableDictionaryRef channels,
    CFMutableDictionaryRef *subChannels,
    uint64_t channel_id,
    CFDictionaryRef options);

extern CFMutableDictionaryRef IOReportCopyChannelsInGroup(
    CFStringRef group, CFStringRef subgroup,
    uint64_t a, uint64_t b, uint64_t c);

extern void IOReportMergeChannels(
    CFMutableDictionaryRef target, CFDictionaryRef source, CFTypeRef options);

extern CFDictionaryRef IOReportCreateSamples(
    IOReportSubscriptionRef sub,
    CFMutableDictionaryRef channels,
    CFErrorRef *error);

extern CFDictionaryRef IOReportCreateSamplesDelta(
    CFDictionaryRef s1, CFDictionaryRef s2, CFErrorRef *error);

extern void IOReportIterate(
    CFDictionaryRef samples,
    int (^callback)(IOReportSampleRef));

extern CFStringRef IOReportChannelGetChannelName(IOReportSampleRef sample);
extern CFStringRef IOReportChannelGetSubGroup(IOReportSampleRef sample);
extern int32_t     IOReportStateGetCount(IOReportSampleRef sample);
extern double      IOReportStateGetDutyCycle(IOReportSampleRef sample, int32_t idx);
extern CFStringRef IOReportStateGetNameForIndex(IOReportSampleRef sample, int32_t idx);
extern long        IOReportGetChannelCount(CFDictionaryRef channels);

/* ── Apollo bridge types ────────────────────────────────────────────────────── */

/* Maximum performance states per channel (Apple Silicon has ≤16) */
#define APOLLO_MAX_STATES 32

typedef struct {
    char    subgroup[128];
    char    channel[256];
    int32_t state_count;    /* >0 means duty_cycles/state_names are valid */
    double  duty_cycles[APOLLO_MAX_STATES];
    char    state_names[APOLLO_MAX_STATES][64];
} ApolloIOReportChannel;

typedef void (*ApolloIOReportCallback)(const ApolloIOReportChannel *ch, void *ctx);

/* ── Bridge functions ────────────────────────────────────────────────────────── */

/*
 * apollo_ioreport_iterate — wraps IOReportIterate (block) with a plain C callback.
 *
 * Extracts channel name, subgroup, and per-state duty cycles.
 * Called once per delta sample to populate ApolloIOReportChannel.
 */
void apollo_ioreport_iterate(
    CFDictionaryRef samples,
    ApolloIOReportCallback cb,
    void *ctx)
{
    if (!samples || !cb) return;

    IOReportIterate(samples, ^int(IOReportSampleRef sample) {
        ApolloIOReportChannel ch;
        memset(&ch, 0, sizeof(ch));

        CFStringRef subgroup_ref = IOReportChannelGetSubGroup(sample);
        CFStringRef channel_ref = IOReportChannelGetChannelName(sample);

        if (subgroup_ref) {
            CFStringGetCString(subgroup_ref, ch.subgroup, sizeof(ch.subgroup),
                               kCFStringEncodingUTF8);
        }
        if (channel_ref) {
            CFStringGetCString(channel_ref, ch.channel, sizeof(ch.channel),
                               kCFStringEncodingUTF8);
        }

        ch.state_count = IOReportStateGetCount(sample);

        if (ch.state_count > 0) {
            /* Performance state distribution (e.g., CPU cluster freq states) */
            int32_t n = ch.state_count < APOLLO_MAX_STATES
                      ? ch.state_count : APOLLO_MAX_STATES;
            for (int32_t i = 0; i < n; i++) {
                ch.duty_cycles[i] = IOReportStateGetDutyCycle(sample, i);
                CFStringRef name = IOReportStateGetNameForIndex(sample, i);
                if (name) {
                    CFStringGetCString(name, ch.state_names[i],
                                       sizeof(ch.state_names[i]),
                                       kCFStringEncodingUTF8);
                }
            }
        }

        cb(&ch, ctx);
        return 0; /* kIOReportIterOk */
    });
}

/*
 * apollo_ioreport_create_subscription — create subscription for given group names.
 *
 * group_names: array of C strings ("CPU Stats", "GPU Stats")
 * group_count: number of groups
 * out_channels: receives the subscribed channel set (caller must CFRelease)
 *
 * Returns IOReportSubscriptionRef or NULL on failure.
 */
IOReportSubscriptionRef apollo_ioreport_create_subscription(
    CFMutableDictionaryRef *out_channels,
    const char **group_names,
    int group_count)
{
    CFMutableDictionaryRef all_channels = NULL;
    *out_channels = NULL;

    for (int i = 0; i < group_count; i++) {
        CFStringRef group = CFStringCreateWithCString(
            kCFAllocatorDefault, group_names[i], kCFStringEncodingUTF8);
        if (!group) continue;

        CFStringRef subgroup = NULL;
        if (strcmp(group_names[i], "CPU Stats") == 0) {
            subgroup = CFSTR("CPU Core Performance States");
        } else if (strcmp(group_names[i], "GPU Stats") == 0) {
            subgroup = CFSTR("GPU Performance States");
        }
        CFMutableDictionaryRef ch = subgroup ?
            IOReportCopyChannelsInGroup(group, subgroup, 0, 0, 0) : NULL;
        CFRelease(group);

        if (!ch) continue;

        if (all_channels == NULL) {
            all_channels = ch;
        } else {
            IOReportMergeChannels(all_channels, ch, NULL);
            CFRelease(ch);
        }
    }

    if (!all_channels) {
        return NULL;
    }

    CFMutableDictionaryRef sub_channels = NULL;
    IOReportSubscriptionRef sub = IOReportCreateSubscription(
        NULL, all_channels, &sub_channels, 0, NULL);

    CFRelease(all_channels);
    if (!sub || !sub_channels || IOReportGetChannelCount(sub_channels) <= 0) {
        if (sub_channels) CFRelease(sub_channels);
        if (sub) CFRelease(sub);
        return NULL;
    }
    *out_channels = sub_channels;
    return sub;
}

/*
 * apollo_ioreport_sample — take an instantaneous sample.
 * Returns CFDictionaryRef that must be CFRelease'd by caller.
 */
CFDictionaryRef apollo_ioreport_sample(
    IOReportSubscriptionRef sub,
    CFMutableDictionaryRef channels)
{
    return IOReportCreateSamples(sub, channels, NULL);
}

/*
 * apollo_ioreport_delta — compute delta between two samples.
 * Returns CFDictionaryRef that must be CFRelease'd by caller.
 */
CFDictionaryRef apollo_ioreport_delta(CFDictionaryRef s1, CFDictionaryRef s2)
{
    if (!s1 || !s2) return NULL;
    return IOReportCreateSamplesDelta(s1, s2, NULL);
}

/*
 * apollo_ioreport_release — release a CFTypeRef returned by this bridge.
 */
void apollo_ioreport_release(void *ref)
{
    if (ref) CFRelease((CFTypeRef)ref);
}
