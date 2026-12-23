#import <AppKit/AppKit.h>
#include <stdint.h>

void apollo_run_foreground_observer(void (*callback)(int32_t)) {
    @autoreleasepool {
        NSWorkspace *workspace = NSWorkspace.sharedWorkspace;
        NSNotificationCenter *center = workspace.notificationCenter;
        id observer = [center addObserverForName:NSWorkspaceDidActivateApplicationNotification
                                           object:workspace
                                            queue:NSOperationQueue.mainQueue
                                       usingBlock:^(NSNotification *note) {
            NSRunningApplication *app = note.userInfo[NSWorkspaceApplicationKey];
            if (app != nil) callback(app.processIdentifier);
        }];
        NSRunLoop *runLoop = NSRunLoop.mainRunLoop;
        for (;;) {
            @autoreleasepool {
                if (![runLoop runMode:NSDefaultRunLoopMode beforeDate:NSDate.distantFuture]) break;
            }
        }
        [center removeObserver:observer];
    }
}
