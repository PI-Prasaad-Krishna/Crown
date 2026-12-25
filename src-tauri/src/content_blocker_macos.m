#import <Foundation/Foundation.h>
#import <WebKit/WebKit.h>
#import <objc/runtime.h>

static const void *kCrownRuleGenerationKey = &kCrownRuleGenerationKey;

static uint64_t crown_bump_webview_generation(WKWebView *webView) {
    NSNumber *prev = objc_getAssociatedObject(webView, kCrownRuleGenerationKey);
    uint64_t next = (prev ? [prev unsignedLongLongValue] : 0) + 1;
    objc_setAssociatedObject(webView, kCrownRuleGenerationKey, @(next), OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    return next;
}

static BOOL crown_is_current_generation(WKWebView *webView, uint64_t expectedGen) {
    NSNumber *cur = objc_getAssociatedObject(webView, kCrownRuleGenerationKey);
    return cur && [cur unsignedLongLongValue] == expectedGen;
}

static void crown_prune_stale_store_entries(WKContentRuleListStore *store, NSString * _Nullable keepRuleId) {
    if (!store) {
        return;
    }
    [store getAvailableContentRuleListIdentifiers:^(NSArray<NSString *> * _Nullable identifiers) {
        if (!identifiers) {
            return;
        }
        for (NSString *ident in identifiers) {
            if ([ident hasPrefix:@"crown-shield-"] && (!keepRuleId || ![ident isEqualToString:keepRuleId])) {
                [store removeContentRuleListForIdentifier:ident completionHandler:^(__unused NSError * _Nullable err) {}];
            }
        }
    }];
}

// Attaches (or looks up from WKContentRuleListStore cache) a compiled WebKit Content Blocker
// rule list on the target WKWebView's WKUserContentController on the main thread.
void crown_macos_apply_content_rules(void *wk_webview_ptr, const char *rule_id_utf8, const char *rules_json_utf8) {
    if (!wk_webview_ptr || !rule_id_utf8 || !rules_json_utf8) {
        return;
    }
    @autoreleasepool {
        WKWebView *webView = (__bridge WKWebView *)wk_webview_ptr;
        NSString *ruleId = [NSString stringWithUTF8String:rule_id_utf8];
        NSString *rulesJson = [NSString stringWithUTF8String:rules_json_utf8];
        if (!webView || !ruleId || !rulesJson) {
            return;
        }

        // Retain strongly across async main-queue & store callbacks under ARC.
        WKWebView *strongWebView = webView;
        dispatch_async(dispatch_get_main_queue(), ^{
            uint64_t gen = crown_bump_webview_generation(strongWebView);
            WKContentRuleListStore *store = [WKContentRuleListStore defaultStore];
            if (!store) {
                return;
            }
            [store lookUpContentRuleListForIdentifier:ruleId
                                    completionHandler:^(WKContentRuleList * _Nullable cachedList, NSError * _Nullable lookupErr) {
                (void)lookupErr;
                if (!crown_is_current_generation(strongWebView, gen)) {
                    return;
                }
                if (cachedList) {
                    WKUserContentController *ucc = strongWebView.configuration.userContentController;
                    if (ucc) {
                        [ucc removeAllContentRuleLists];
                        [ucc addContentRuleList:cachedList];
                    }
                    return;
                }
                [store compileContentRuleListForIdentifier:ruleId
                                    encodedContentRuleList:rulesJson
                                         completionHandler:^(WKContentRuleList * _Nullable compiledList, NSError * _Nullable compileErr) {
                    if (!crown_is_current_generation(strongWebView, gen)) {
                        return;
                    }
                    if (!compiledList) {
                        if (compileErr) {
                            NSLog(@"[Crown Shield] WKContentRuleList compile failed (code=%ld)", (long)compileErr.code);
                        }
                        return;
                    }
                    WKUserContentController *ucc = strongWebView.configuration.userContentController;
                    if (ucc) {
                        [ucc removeAllContentRuleLists];
                        [ucc addContentRuleList:compiledList];
                    }
                    crown_prune_stale_store_entries(store, ruleId);
                }];
            }];
        });
    }
}

void crown_macos_clear_content_rules(void *wk_webview_ptr) {
    if (!wk_webview_ptr) {
        return;
    }
    @autoreleasepool {
        WKWebView *strongWebView = (__bridge WKWebView *)wk_webview_ptr;
        dispatch_async(dispatch_get_main_queue(), ^{
            (void)crown_bump_webview_generation(strongWebView);
            WKUserContentController *ucc = strongWebView.configuration.userContentController;
            if (ucc) {
                [ucc removeAllContentRuleLists];
            }
        });
    }
}

void crown_macos_purge_cached_rules(void) {
    @autoreleasepool {
        dispatch_async(dispatch_get_main_queue(), ^{
            WKContentRuleListStore *store = [WKContentRuleListStore defaultStore];
            crown_prune_stale_store_entries(store, nil);
        });
    }
}
