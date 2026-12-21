#import <AVFoundation/AVFoundation.h>
#import <AppKit/AppKit.h>
#import <IOKit/hidsystem/IOHIDLib.h>
#include <Security/Authorization.h>
#include <Security/AuthorizationTags.h>

#include <CoreGraphics/CoreGraphics.h>
#include <algorithm>
#include <vector>
#include <map>
#include <set>
#include <mutex>
#include <string>
#include <utility>

extern "C" bool CanUseNewApiForScreenCaptureCheck() {
    #ifdef NO_InputMonitoringAuthStatus
    return false;
    #else
    NSOperatingSystemVersion version = [[NSProcessInfo processInfo] operatingSystemVersion];
    return version.majorVersion >= 11;
    #endif
}

extern "C" uint32_t majorVersion() {
    NSOperatingSystemVersion version = [[NSProcessInfo processInfo] operatingSystemVersion];
    return version.majorVersion;
}

extern "C" bool IsCanScreenRecording(bool prompt) {
    #ifdef NO_InputMonitoringAuthStatus
    return false;
    #else
    bool res = CGPreflightScreenCaptureAccess();
    if (!res && prompt) {
        CGRequestScreenCaptureAccess();
    }
    return res;
    #endif
}


// https://github.com/codebytere/node-mac-permissions/blob/main/permissions.mm

extern "C" bool InputMonitoringAuthStatus(bool prompt) {
    #ifdef NO_InputMonitoringAuthStatus
    return true;
    #else
    if (floor(NSAppKitVersionNumber) >= NSAppKitVersionNumber10_15) {
        IOHIDAccessType theType = IOHIDCheckAccess(kIOHIDRequestTypeListenEvent);
        NSLog(@"IOHIDCheckAccess = %d, kIOHIDAccessTypeGranted = %d", theType, kIOHIDAccessTypeGranted);
        switch (theType) {
            case kIOHIDAccessTypeGranted:
                return true;
                break;
            case kIOHIDAccessTypeDenied: {
                if (prompt) {
                    NSString *urlString = @"x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent";
                    [[NSWorkspace sharedWorkspace] openURL:[NSURL URLWithString:urlString]];
                }
                break;
            }
            case kIOHIDAccessTypeUnknown: {
                if (prompt) {
                    bool result = IOHIDRequestAccess(kIOHIDRequestTypeListenEvent);
                    NSLog(@"IOHIDRequestAccess result = %d", result);
                }
                break;
            }
            default:
                break;
        }
    } else {
        return true;
    }
    return false;
    #endif
}

extern "C" bool Elevate(char* process, char** args) {
    AuthorizationRef authRef;
    OSStatus status;

    status = AuthorizationCreate(NULL, kAuthorizationEmptyEnvironment,
                                kAuthorizationFlagDefaults, &authRef);
    if (status != errAuthorizationSuccess) {
        printf("Failed to create AuthorizationRef\n");
        return false;
    }

    AuthorizationItem authItem = {kAuthorizationRightExecute, 0, NULL, 0};
    AuthorizationRights authRights = {1, &authItem};
    AuthorizationFlags flags = kAuthorizationFlagDefaults |
                                kAuthorizationFlagInteractionAllowed |
                                kAuthorizationFlagPreAuthorize |
                                kAuthorizationFlagExtendRights;
    status = AuthorizationCopyRights(authRef, &authRights, kAuthorizationEmptyEnvironment, flags, NULL);
    if (status != errAuthorizationSuccess) {
        printf("Failed to authorize\n");
        return false;
    }

    if (process != NULL) {
        FILE *pipe = NULL;
        status = AuthorizationExecuteWithPrivileges(authRef, process, kAuthorizationFlagDefaults, args, &pipe);
        if (status != errAuthorizationSuccess) {
            printf("Failed to run as root\n");
            AuthorizationFree(authRef, kAuthorizationFlagDefaults);
            return false;
        }
    }

    AuthorizationFree(authRef, kAuthorizationFlagDefaults);
    return true;
}

extern "C" bool MacCheckAdminAuthorization() {
    return Elevate(NULL, NULL);
}

// https://gist.github.com/briankc/025415e25900750f402235dbf1b74e42
extern "C" float BackingScaleFactor(uint32_t display) {
    @autoreleasepool {
        NSArray<NSScreen *> *screens = [NSScreen screens];
        for (NSScreen *screen in screens) {
            NSDictionary *deviceDescription = [screen deviceDescription];
            NSNumber *screenNumber = [deviceDescription objectForKey:@"NSScreenNumber"];
            CGDirectDisplayID screenDisplayID = [screenNumber unsignedIntValue];
            if (screenDisplayID == display) {
                return [screen backingScaleFactor];
            }
        }
        return 1;
    }
}

// https://github.com/jhford/screenresolution/blob/master/cg_utils.c
// https://github.com/jdoupe/screenres/blob/master/setgetscreen.m

size_t bitDepth(CGDisplayModeRef mode) {
    size_t depth = 0;
    // Deprecated, same display same bpp? 
    // https://stackoverflow.com/questions/8210824/how-to-avoid-cgdisplaymodecopypixelencoding-to-get-bpp
    // https://github.com/libsdl-org/SDL/pull/6628
	CFStringRef pixelEncoding = CGDisplayModeCopyPixelEncoding(mode);	
    // my numerical representation for kIO16BitFloatPixels and kIO32bitFloatPixels	
    // are made up and possibly non-sensical	
    if (kCFCompareEqualTo == CFStringCompare(pixelEncoding, CFSTR(kIO32BitFloatPixels), kCFCompareCaseInsensitive)) {	
        depth = 96;	
    } else if (kCFCompareEqualTo == CFStringCompare(pixelEncoding, CFSTR(kIO64BitDirectPixels), kCFCompareCaseInsensitive)) {	
        depth = 64;	
    } else if (kCFCompareEqualTo == CFStringCompare(pixelEncoding, CFSTR(kIO16BitFloatPixels), kCFCompareCaseInsensitive)) {	
        depth = 48;	
    } else if (kCFCompareEqualTo == CFStringCompare(pixelEncoding, CFSTR(IO32BitDirectPixels), kCFCompareCaseInsensitive)) {	
        depth = 32;	
    } else if (kCFCompareEqualTo == CFStringCompare(pixelEncoding, CFSTR(kIO30BitDirectPixels), kCFCompareCaseInsensitive)) {	
        depth = 30;	
    } else if (kCFCompareEqualTo == CFStringCompare(pixelEncoding, CFSTR(IO16BitDirectPixels), kCFCompareCaseInsensitive)) {	
        depth = 16;	
    } else if (kCFCompareEqualTo == CFStringCompare(pixelEncoding, CFSTR(IO8BitIndexedPixels), kCFCompareCaseInsensitive)) {	
        depth = 8;	
    }	
    CFRelease(pixelEncoding);	
    return depth;	
}

static bool isHiDPIMode(CGDisplayModeRef mode) {
    // Check if the mode is HiDPI by comparing pixel width to width
    // If pixel width is greater than width, it's a HiDPI mode
    return CGDisplayModeGetPixelWidth(mode) > CGDisplayModeGetWidth(mode);
}

CFArrayRef getAllModes(CGDirectDisplayID display) {
    // Create options dictionary to include HiDPI modes
    CFMutableDictionaryRef options = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        0,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks);
    // Include HiDPI modes
    CFDictionarySetValue(options, kCGDisplayShowDuplicateLowResolutionModes, kCFBooleanTrue);
    CFArrayRef allModes = CGDisplayCopyAllDisplayModes(display, options);
    CFRelease(options);
    return allModes;
}

extern "C" bool MacGetModeNum(CGDirectDisplayID display, uint32_t *numModes) {
    CFArrayRef allModes = getAllModes(display);
    if (allModes == NULL) {
        return false;
    }
    *numModes = CFArrayGetCount(allModes);
    CFRelease(allModes);
    return true;
}

extern "C" bool MacGetModes(CGDirectDisplayID display, uint32_t *widths, uint32_t *heights, bool *hidpis, uint32_t max, uint32_t *numModes) {
    CGDisplayModeRef currentMode = CGDisplayCopyDisplayMode(display);
    if (currentMode == NULL) {
        return false;
    }
    CFArrayRef allModes = getAllModes(display);
    if (allModes == NULL) {
        CGDisplayModeRelease(currentMode);
        return false;
    }
    uint32_t allModeCount = CFArrayGetCount(allModes);
    uint32_t realNum = 0;
    for (uint32_t i = 0; i < allModeCount && realNum < max; i++) {
        CGDisplayModeRef mode = (CGDisplayModeRef)CFArrayGetValueAtIndex(allModes, i);
        if (CGDisplayModeGetRefreshRate(currentMode) == CGDisplayModeGetRefreshRate(mode) &&
            bitDepth(currentMode) == bitDepth(mode)) {
            widths[realNum] = (uint32_t)CGDisplayModeGetWidth(mode);
            heights[realNum] = (uint32_t)CGDisplayModeGetHeight(mode);
            hidpis[realNum] = isHiDPIMode(mode);
            realNum++;
        }
    }
    *numModes = realNum;
    CGDisplayModeRelease(currentMode);
    CFRelease(allModes);
    return true;
}

extern "C" bool MacGetMode(CGDirectDisplayID display, uint32_t *width, uint32_t *height) {
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
    if (mode == NULL) {
        return false;
    }
    *width = (uint32_t)CGDisplayModeGetWidth(mode);
    *height = (uint32_t)CGDisplayModeGetHeight(mode);
    CGDisplayModeRelease(mode);
    return true;
}

static bool setDisplayToMode(CGDirectDisplayID display, CGDisplayModeRef mode) {
    CGError rc;
    CGDisplayConfigRef config;
    rc = CGBeginDisplayConfiguration(&config);
    if (rc != kCGErrorSuccess) {
        return false;
    }
    rc = CGConfigureDisplayWithDisplayMode(config, display, mode, NULL);
    if (rc != kCGErrorSuccess) {
        return false;
    }
    rc = CGCompleteDisplayConfiguration(config, kCGConfigureForSession);
    if (rc != kCGErrorSuccess) {
        return false;
    }
    return true;
}

// Set the display to a specific mode based on width and height.
// Returns true if the display mode was successfully changed, false otherwise.
// If no such mode is available, it will not change the display mode.
//
// If `tryHiDPI` is true, it will try to set the display to a HiDPI mode if available.
// If no HiDPI mode is available, it will fall back to a non-HiDPI mode with the same resolution.
// If `tryHiDPI` is false, it sets the display to the first mode with the same resolution, no matter if it's HiDPI or not.
extern "C" bool MacSetMode(CGDirectDisplayID display, uint32_t width, uint32_t height, bool tryHiDPI)
{
    bool ret = false;
    CGDisplayModeRef currentMode = CGDisplayCopyDisplayMode(display);
    if (currentMode == NULL) {
        return ret;
    }
    CFArrayRef allModes = getAllModes(display);

    if (allModes == NULL) {
        CGDisplayModeRelease(currentMode);
        return ret;
    }
    int numModes = CFArrayGetCount(allModes);
    CGDisplayModeRef preferredHiDPIMode = NULL;
    CGDisplayModeRef fallbackMode = NULL;
    for (int i = 0; i < numModes; i++) {
        CGDisplayModeRef mode = (CGDisplayModeRef)CFArrayGetValueAtIndex(allModes, i);
        if (width == CGDisplayModeGetWidth(mode) &&
            height == CGDisplayModeGetHeight(mode) && 
            CGDisplayModeGetRefreshRate(currentMode) == CGDisplayModeGetRefreshRate(mode) &&
            bitDepth(currentMode) == bitDepth(mode)) {

            if (isHiDPIMode(mode)) {
                preferredHiDPIMode = mode;
                break;
            } else {
                fallbackMode = mode;
                if (!tryHiDPI) {
                    break;
                }
            }
        }
    }

    if (preferredHiDPIMode) {
        ret = setDisplayToMode(display, preferredHiDPIMode);
    } else if (fallbackMode) {
        ret = setDisplayToMode(display, fallbackMode);
    }

    CGDisplayModeRelease(currentMode);
    CFRelease(allModes);
    return ret;
}

static CFMachPortRef g_eventTap = NULL;
static CFRunLoopSourceRef g_runLoopSource = NULL;
static std::mutex g_privacyModeMutex;
static bool g_privacyModeActive = false;

// Callbacks and delayed checks from a previous activation must not affect its successor.
static uintptr_t g_privacyGeneration = 0;
static id g_wakeObserver = nil;
static id g_screensWakeObserver = nil;

// Timestamp of the last display reconfiguration event (in milliseconds).
// Used for debouncing rapid successive changes (e.g., multiple resolution changes).
static uint64_t g_lastReconfigTimestamp = 0;

// Flag indicating whether a delayed blackout reapplication is already scheduled.
// Prevents multiple concurrent delayed tasks from being created.
static bool g_blackoutReapplicationScheduled = false;

// Use CFStringRef (UUID) as key instead of CGDirectDisplayID for stability across reconnections
// CGDirectDisplayID can change when displays are reconnected, but UUID remains stable
static std::map<std::string, std::vector<CGGammaValue>> g_originalGammas;

// The event source user data value used by enigo library for injected events.
// This allows us to distinguish remote input (which should be allowed) from local physical input.
// See: libs/enigo/src/macos/macos_impl.rs - ENIGO_INPUT_EXTRA_VALUE
static const int64_t ENIGO_INPUT_EXTRA_VALUE = 100;

// Duration in milliseconds to monitor and enforce blackout after display reconfiguration.
// macOS may restore default gamma (via ColorSync) at unpredictable times after display changes,
// so we need to actively monitor and reapply blackout during this period.
static const int64_t DISPLAY_RECONFIG_MONITOR_DURATION_MS = 5000;

// Interval in milliseconds between gamma checks during the monitoring period.
static const int64_t GAMMA_CHECK_INTERVAL_MS = 200;

// Helper function to get UUID string from DisplayID
static std::string GetDisplayUUID(CGDirectDisplayID displayId) {
    CFUUIDRef uuid = CGDisplayCreateUUIDFromDisplayID(displayId);
    if (uuid == NULL) {
        return "";
    }
    CFStringRef uuidStr = CFUUIDCreateString(kCFAllocatorDefault, uuid);
    CFRelease(uuid);
    if (uuidStr == NULL) {
        return "";
    }
    char buffer[128];
    if (CFStringGetCString(uuidStr, buffer, sizeof(buffer), kCFStringEncodingUTF8)) {
        CFRelease(uuidStr);
        return std::string(buffer);
    }
    CFRelease(uuidStr);
    return "";
}

using OnlineDisplays = std::map<std::string, CGDirectDisplayID>;

static OnlineDisplays GetOnlineDisplays() {
    uint32_t count = 0;
    if (CGGetOnlineDisplayList(0, NULL, &count) != kCGErrorSuccess || count == 0 || count == UINT32_MAX) {
        return {};
    }
    // One spare slot detects a hot-plug instead of accepting a truncated list.
    std::vector<CGDirectDisplayID> displays(count + 1);
    uint32_t actual = 0;
    if (CGGetOnlineDisplayList(count + 1, displays.data(), &actual) != kCGErrorSuccess || actual != count) {
        return {};
    }
    OnlineDisplays online;
    for (uint32_t i = 0; i < actual; ++i) {
        auto uuid = GetDisplayUUID(displays[i]);
        if (uuid.empty() || !online.emplace(uuid, displays[i]).second) {
            return {};
        }
    }
    return online;
}

// Helper function to restore gamma values for all displays in g_originalGammas.
// Returns true if all displays were restored successfully, false if any failed.
// Note: This function does NOT clear g_originalGammas - caller should do that if needed.
static bool RestoreAllGammas() {
    const auto online = GetOnlineDisplays();
    if (online.empty()) return false;
    bool allSuccess = true;
    for (auto const& [uuid, gamma] : g_originalGammas) {
        const auto it = online.find(uuid);
        if (it == online.end()) {
            NSLog(@"Display with UUID %s no longer online, skipping gamma restore", uuid.c_str());
            continue;
        }
        CGDirectDisplayID d = it->second;
        
        uint32_t sampleCount = gamma.size() / 3;
        if (sampleCount > 0) {
            const CGGammaValue* red = gamma.data();
            const CGGammaValue* green = red + sampleCount;
            const CGGammaValue* blue = green + sampleCount;
            CGError error = CGSetDisplayTransferByTable(d, sampleCount, red, green, blue);
            if (error != kCGErrorSuccess) {
                NSLog(@"Failed to restore gamma for display (ID: %u, UUID: %s, error: %d)", (unsigned)d, uuid.c_str(), error);
                allSuccess = false;
            }
        }
    }
    return allSuccess;
}

// Helper function to apply blackout to a single display
static bool ApplyBlackoutToDisplay(CGDirectDisplayID display) {
    uint32_t capacity = CGDisplayGammaTableCapacity(display);
    if (capacity > 0) {
        std::vector<CGGammaValue> zeros(capacity, 0.0f);
        CGError error = CGSetDisplayTransferByTable(display, capacity, zeros.data(), zeros.data(), zeros.data());
        if (error != kCGErrorSuccess) {
            NSLog(@"ApplyBlackoutToDisplay: Failed to set gamma for display %u (error %d)", (unsigned)display, error);
            return false;
        }
        return true;
    }
    NSLog(@"ApplyBlackoutToDisplay: Display %u has zero gamma table capacity, blackout not supported", (unsigned)display);
    return false;
}

// Forward declaration - defined later in the file
// Must be called while holding g_privacyModeMutex
static bool TurnOffPrivacyModeInternal();

// Helper function to get current timestamp in milliseconds
static uint64_t GetCurrentTimestampMs() {
    return (uint64_t)(CFAbsoluteTimeGetCurrent() * 1000.0);
}

static bool ReadGamma(CGDirectDisplayID display, std::vector<CGGammaValue>& gamma) {
    uint32_t capacity = CGDisplayGammaTableCapacity(display);
    if (capacity == 0) return false;
    std::vector<CGGammaValue> red(capacity), green(capacity), blue(capacity);
    uint32_t sampleCount = 0;
    if (CGGetDisplayTransferByTable(display, capacity, red.data(), green.data(), blue.data(), &sampleCount) != kCGErrorSuccess ||
        sampleCount == 0 || sampleCount > capacity) {
        return false;
    }
    gamma.assign(red.begin(), red.begin() + sampleCount);
    gamma.insert(gamma.end(), green.begin(), green.begin() + sampleCount);
    gamma.insert(gamma.end(), blue.begin(), blue.begin() + sampleCount);
    return true;
}

static bool EventTapEnabled() {
    return g_eventTap && CFMachPortIsValid(g_eventTap) &&
           g_runLoopSource && CFRunLoopSourceIsValid(g_runLoopSource) &&
           CFRunLoopContainsSource(CFRunLoopGetMain(), g_runLoopSource, kCFRunLoopDefaultMode) &&
           CGEventTapIsEnabled(g_eventTap);
}

static bool IsDisplayBlackedOut(CGDirectDisplayID display) {
    std::vector<CGGammaValue> gamma;
    return ReadGamma(display, gamma) &&
           std::all_of(gamma.begin(), gamma.end(), [](CGGammaValue value) { return value == 0.f; });
}

static constexpr bool CompleteBlackout(size_t online, size_t confirmed) {
    return online > 0 && confirmed == online;
}

static_assert(!CompleteBlackout(0, 0) && !CompleteBlackout(1, 0), "No confirmed display is not success");
static_assert(!CompleteBlackout(2, 1) && CompleteBlackout(2, 2), "Skipped displays must fail activation");

static bool AllDisplaysBlackedOut(const OnlineDisplays& online) {
    size_t confirmed = 0;
    for (const auto& [uuid, display] : online) {
        if (g_originalGammas.count(uuid) && IsDisplayBlackedOut(display)) ++confirmed;
    }
    return CompleteBlackout(online.size(), confirmed) && online == GetOnlineDisplays();
}

// Save every original before the first write, even when the monitor sees a
// newly attached display before its add notification arrives.
static bool EnsurePrivacyCoverage() {
    if (!EventTapEnabled()) return false;
    const auto online = GetOnlineDisplays();
    for (const auto& [uuid, display] : online) {
        if (g_originalGammas.count(uuid)) continue;
        std::vector<CGGammaValue> gamma;
        if (!ReadGamma(display, gamma)) {
            // Initial setup hasn't written any gamma yet. Don't reset ColorSync
            // if a different display failed this preflight.
            if (!g_privacyModeActive) g_originalGammas.clear();
            return false;
        }
        g_originalGammas.emplace(uuid, std::move(gamma));
    }
    for (const auto& [uuid, display] : online) {
        if ((!g_privacyModeActive || !IsDisplayBlackedOut(display)) && !ApplyBlackoutToDisplay(display)) {
            return false;
        }
    }
    return AllDisplaysBlackedOut(online) && EventTapEnabled();
}

extern "C" void MacPrivacyModeCoverage(bool *displays, bool *input) {
    std::lock_guard<std::mutex> lock(g_privacyModeMutex);
    *displays = g_privacyModeActive && AllDisplaysBlackedOut(GetOnlineDisplays());
    *input = g_privacyModeActive && EventTapEnabled();
}

// Internal function that monitors and enforces blackout for a period after display reconfiguration.
// This function checks gamma values periodically and reapplies blackout if needed.
// Only the delayed block acquires the mutex; schedule it while holding the lock.
static void RunBlackoutMonitor() {
    const uintptr_t generation = g_privacyGeneration;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(GAMMA_CHECK_INTERVAL_MS * NSEC_PER_MSEC)), dispatch_get_main_queue(), ^{
        std::lock_guard<std::mutex> lock(g_privacyModeMutex);
        if (!g_privacyModeActive || generation != g_privacyGeneration) return;
        
        uint64_t now = GetCurrentTimestampMs();
        
        // Calculate effective end time based on the last reconfig event
        uint64_t effectiveEndTime = g_lastReconfigTimestamp + DISPLAY_RECONFIG_MONITOR_DURATION_MS;
        
        if (!EnsurePrivacyCoverage()) {
            TurnOffPrivacyModeInternal();
            return;
        }
        
        // Continue monitoring if we haven't reached the end time
        if (now < effectiveEndTime) {
            RunBlackoutMonitor();
        } else {
            NSLog(@"Blackout monitoring period ended");
            g_blackoutReapplicationScheduled = false;
        }
    });
}

// Helper function to start monitoring and enforcing blackout after display reconfiguration.
// This is used after display reconfiguration events because macOS may restore
// default gamma (via ColorSync) at unpredictable times after display changes.
// Note: This function should be called while holding g_privacyModeMutex.
static void ScheduleDelayedBlackoutReapplication(const char* reason) {
    // Update timestamp to current time
    g_lastReconfigTimestamp = GetCurrentTimestampMs();
    
    NSLog(@"Starting blackout monitor: %s", reason);
    
    // Only schedule if not already scheduled
    if (!g_blackoutReapplicationScheduled) {
        g_blackoutReapplicationScheduled = true;
        RunBlackoutMonitor();
    }
    // If already scheduled, the running monitor will see the updated timestamp
    // and extend its monitoring period
}

// Never take the mutex or remove a callback from inside a system callback.
static void SchedulePrivacyCheck(uintptr_t generation) {
    dispatch_async(dispatch_get_main_queue(), ^{
        std::lock_guard<std::mutex> lock(g_privacyModeMutex);
        if (!g_privacyModeActive || generation != g_privacyGeneration) return;
        if (!EnsurePrivacyCoverage()) {
            TurnOffPrivacyModeInternal();
            return;
        }
        ScheduleDelayedBlackoutReapplication("after wake or display change");
    });
}

static void DisplayReconfigurationCallback(CGDirectDisplayID, CGDisplayChangeSummaryFlags flags, void *userInfo) {
    if (!(flags & kCGDisplayBeginConfigurationFlag)) {
        SchedulePrivacyCheck(reinterpret_cast<uintptr_t>(userInfo));
    }
}

CGEventRef MyEventTapCallback(CGEventTapProxy proxy, CGEventType type, CGEventRef event, void *refcon) {
    (void)proxy;
    // Never re-enable a tap the user or the system disabled.
    if (type == kCGEventTapDisabledByTimeout || type == kCGEventTapDisabledByUserInput) {
        const uintptr_t generation = reinterpret_cast<uintptr_t>(refcon);
        dispatch_async(dispatch_get_main_queue(), ^{
            std::lock_guard<std::mutex> lock(g_privacyModeMutex);
            if (g_privacyModeActive && generation == g_privacyGeneration) {
                TurnOffPrivacyModeInternal();
            }
        });
        return event;
    }
    
    // Allow events explicitly injected by enigo (remote input), identified via custom user data.
    int64_t userData = CGEventGetIntegerValueField(event, kCGEventSourceUserData);
    if (userData == ENIGO_INPUT_EXTRA_VALUE) {
        return event;
    }
    // Block local physical HID input.
    if (CGEventGetIntegerValueField(event, kCGEventSourceStateID) == kCGEventSourceStateHIDSystemState) {
        return NULL;
    }
    return event;
}

// CFRunLoop source operations are thread-safe. Keep delivery on the main loop
// without waiting for the main queue under either the Rust or the native lock.
static bool SetupEventTap(void *context) {
    CGEventMask eventMask = (1 << kCGEventKeyDown) | (1 << kCGEventKeyUp) |
                            (1 << kCGEventLeftMouseDown) | (1 << kCGEventLeftMouseUp) |
                            (1 << kCGEventRightMouseDown) | (1 << kCGEventRightMouseUp) |
                            (1 << kCGEventOtherMouseDown) | (1 << kCGEventOtherMouseUp) |
                            (1 << kCGEventLeftMouseDragged) | (1 << kCGEventRightMouseDragged) |
                            (1 << kCGEventOtherMouseDragged) |
                            (1 << kCGEventMouseMoved) | (1 << kCGEventScrollWheel);
    g_eventTap = CGEventTapCreate(kCGHIDEventTap, kCGHeadInsertEventTap, kCGEventTapOptionDefault,
                                  eventMask, MyEventTapCallback, context);
    if (!g_eventTap) return false;
    g_runLoopSource = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, g_eventTap, 0);
    if (!g_runLoopSource) return false;
    CFRunLoopAddSource(CFRunLoopGetMain(), g_runLoopSource, kCFRunLoopCommonModes);
    CGEventTapEnable(g_eventTap, true);
    CFRunLoopWakeUp(CFRunLoopGetMain());
    return EventTapEnabled();
}

static void TeardownEventTap() {
    if (g_eventTap && CFMachPortIsValid(g_eventTap)) CGEventTapEnable(g_eventTap, false);
    if (g_runLoopSource) {
        CFRunLoopRemoveSource(CFRunLoopGetMain(), g_runLoopSource, kCFRunLoopCommonModes);
        CFRunLoopSourceInvalidate(g_runLoopSource);
        CFRelease(g_runLoopSource);
        g_runLoopSource = NULL;
    }
    if (g_eventTap) {
        CFMachPortInvalidate(g_eventTap);
        CFRelease(g_eventTap);
        g_eventTap = NULL;
    }
}

// Also rolls back partial setup after successful callback registration.
static bool TurnOffPrivacyModeInternal() {
    g_privacyModeActive = false;
    TeardownEventTap();
    bool success = CGDisplayRemoveReconfigurationCallback(DisplayReconfigurationCallback,
        reinterpret_cast<void *>(g_privacyGeneration)) == kCGErrorSuccess;
    @autoreleasepool {
        NSNotificationCenter *center = [[NSWorkspace sharedWorkspace] notificationCenter];
        if (g_wakeObserver) [center removeObserver:g_wakeObserver];
        if (g_screensWakeObserver) [center removeObserver:g_screensWakeObserver];
        g_wakeObserver = nil;
        g_screensWakeObserver = nil;
    }
    if (!g_originalGammas.empty()) {
        if (!RestoreAllGammas()) success = false;
        // Preserve the ColorSync safety net even if explicit restoration failed.
        CGDisplayRestoreColorSyncSettings();
        g_originalGammas.clear();
    }
    g_lastReconfigTimestamp = 0;
    g_blackoutReapplicationScheduled = false;
    if (!success) NSLog(@"Privacy mode cleanup was incomplete");
    return success;
}

extern "C" bool MacSetPrivacyMode(bool on) {
    std::lock_guard<std::mutex> lock(g_privacyModeMutex);
    if (!on) return !g_privacyModeActive || TurnOffPrivacyModeInternal();
    if (g_privacyModeActive) {
        if (AllDisplaysBlackedOut(GetOnlineDisplays()) && EventTapEnabled()) return true;
        TurnOffPrivacyModeInternal();
        return false;
    }

    const uintptr_t generation = ++g_privacyGeneration;
    void *context = reinterpret_cast<void *>(generation);
    if (CGDisplayRegisterReconfigurationCallback(DisplayReconfigurationCallback, context) != kCGErrorSuccess) {
        return false;
    }
    @autoreleasepool {
        NSNotificationCenter *center = [[NSWorkspace sharedWorkspace] notificationCenter];
        void (^onWake)(NSNotification *) = ^(NSNotification *) { SchedulePrivacyCheck(generation); };
        g_wakeObserver = [center addObserverForName:NSWorkspaceDidWakeNotification object:nil queue:nil usingBlock:onWake];
        g_screensWakeObserver = [center addObserverForName:NSWorkspaceScreensDidWakeNotification object:nil queue:nil usingBlock:onWake];
    }
    if (!g_wakeObserver || !g_screensWakeObserver || !SetupEventTap(context) || !EnsurePrivacyCoverage()) {
        TurnOffPrivacyModeInternal();
        return false;
    }
    g_privacyModeActive = true;
    return true;
}
