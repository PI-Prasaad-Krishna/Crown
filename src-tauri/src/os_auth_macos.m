#import <Foundation/Foundation.h>
#import <LocalAuthentication/LocalAuthentication.h>

// Evaluates macOS LocalAuthentication using LAPolicyDeviceOwnerAuthentication
// (Touch ID with automatic fallback to macOS user login password).
// Returns 1 on verified success, 0 on cancel/failure.
int crown_macos_verify_user(const char *reason_utf8) {
    @autoreleasepool {
        LAContext *context = [[LAContext alloc] init];
        NSError *canEvalError = nil;
        if (![context canEvaluatePolicy:LAPolicyDeviceOwnerAuthentication error:&canEvalError]) {
            return 0;
        }

        NSString *reason = reason_utf8
            ? [NSString stringWithUTF8String:reason_utf8]
            : @"Confirm your identity to access Crown Password Manager";
        if (!reason) {
            reason = @"Confirm your identity to access Crown Password Manager";
        }

        __block int verified = 0;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);

        [context evaluatePolicy:LAPolicyDeviceOwnerAuthentication
                localizedReason:reason
                          reply:^(BOOL success, NSError * _Nullable error) {
            (void)error;
            verified = success ? 1 : 0;
            dispatch_semaphore_signal(sem);
        }];

        dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
        return verified;
    }
}
