// Read-only, interactive macOS 13+ baseline for E03/L01.
// Only primary-console/Quartz session eligibility and notify_check semantics.
// No UID/name is printed and no personal activity, app or screen is inspected.
#include <CoreFoundation/CoreFoundation.h>
#include <CoreGraphics/CGSession.h>
#include <SystemConfiguration/SCDynamicStoreCopySpecific.h>
#include <notify.h>
#include <stdio.h>
#include <unistd.h>

static int session_uid(CFDictionaryRef dict, const char *key_name, int32_t *uid) {
    CFStringRef key = CFStringCreateWithCString(NULL, key_name, kCFStringEncodingUTF8);
    if (!key) return 0;
    CFTypeRef value = CFDictionaryGetValue(dict, key);
    CFRelease(key);
    return value && CFGetTypeID(value) == CFNumberGetTypeID() &&
           CFNumberGetValue((CFNumberRef)value, kCFNumberSInt32Type, uid) && *uid > 0;
}

static int session_bool(CFDictionaryRef dict, const char *key_name) {
    CFStringRef key = CFStringCreateWithCString(NULL, key_name, kCFStringEncodingUTF8);
    if (!key) return 0;
    CFTypeRef value = CFDictionaryGetValue(dict, key);
    CFRelease(key);
    return value && CFGetTypeID(value) == CFBooleanGetTypeID() &&
           CFBooleanGetValue((CFBooleanRef)value);
}

int main(void) {
    uid_t primary_uid = (uid_t)-1;
    gid_t primary_gid = (gid_t)-1;
    CFStringRef user = SCDynamicStoreCopyConsoleUser(NULL, &primary_uid, &primary_gid);
    CFDictionaryRef session = CGSessionCopyCurrentDictionary();
    int32_t quartz_uid = -1;
    int eligible = getuid() > 0 && geteuid() == primary_uid &&
        user && session &&
        session_uid(session, "kCGSSessionUserIDKey", &quartz_uid) &&
        quartz_uid == (int32_t)geteuid() &&
        session_bool(session, "kCGSSessionOnConsoleKey") &&
        session_bool(session, "kCGSessionLoginDoneKey");
    if (user) CFRelease(user);
    if (session) CFRelease(session);
    if (!eligible) {
        puts("E03/L01 primary-console probe: NOT ELIGIBLE (fail closed)");
        return 2;
    }

    const char *names[] = {
        "com.apple.coregraphics.GUIConsoleSessionChanged",
        "com.apple.coregraphics.GUISessionUserChanged",
    };
    int tokens[2] = {-1, -1};
    for (int i = 0; i < 2; i++) {
        if (notify_register_check(names[i], &tokens[i]) != NOTIFY_STATUS_OK)
            goto notify_failed;
        int changed = 0;
        if (notify_check(tokens[i], &changed) != NOTIFY_STATUS_OK)
            goto notify_failed;
        if (notify_check(tokens[i], &changed) != NOTIFY_STATUS_OK)
            goto notify_failed;
    }
    for (int i = 0; i < 2; i++) notify_cancel(tokens[i]);
    puts("E03/L01 primary-console probe: ELIGIBLE; notifications usable (not unlock proof)");
    return 0;

notify_failed:
    for (int i = 0; i < 2; i++)
        if (tokens[i] >= 0) notify_cancel(tokens[i]);
    puts("E03/L01 notifications unavailable (fail closed)");
    return 3;
}
