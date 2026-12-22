// Keychain probe: mirrors the SecKeychain calls ArcMeter's keyring crate makes.
// Never allows UI unless --ui is passed, so "would prompt" is a status code.
#include <CoreFoundation/CoreFoundation.h>
#include <Security/Security.h>
#include <stdio.h>
#include <string.h>
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
#ifndef BUILD_ID
#define BUILD_ID "0"
#endif
__attribute__((used)) static const char build_id[] = "arcmeter-probe-build-" BUILD_ID;

static void say(const char *what, OSStatus s) {
  char text[256] = "";
  CFStringRef m = SecCopyErrorMessageString(s, NULL);
  if (m) { CFStringGetCString(m, text, sizeof text, kCFStringEncodingUTF8); CFRelease(m); }
  printf("%s status=%d (%s)\n", what, (int)s, text);
}
static OSStatus find(const char *svc, const char *acct, UInt32 *n, void **d, SecKeychainItemRef *it) {
  return SecKeychainFindGenericPassword(NULL, strlen(svc), svc, strlen(acct), acct, n, d, it);
}
static void dump_acl(SecKeychainItemRef item) {
  SecAccessRef access = NULL; CFArrayRef acls = NULL;
  OSStatus s = SecKeychainItemCopyAccess(item, &access);
  say("copyAccess", s); if (s) return;
  s = SecAccessCopyACLList(access, &acls); say("copyACLList", s); if (s) return;
  for (CFIndex i = 0; i < CFArrayGetCount(acls); i++) {
    SecACLRef acl = (SecACLRef)CFArrayGetValueAtIndex(acls, i);
    CFArrayRef auths = SecACLCopyAuthorizations(acl), apps = NULL; CFStringRef desc = NULL;
    SecKeychainPromptSelector sel = 0;
    s = SecACLCopyContents(acl, &apps, &desc, &sel);
    printf("acl %ld contents=%d auths=[", (long)i, (int)s);
    for (CFIndex j = 0; auths && j < CFArrayGetCount(auths); j++) {
      char b[128]; CFStringGetCString(CFArrayGetValueAtIndex(auths, j), b, sizeof b, kCFStringEncodingUTF8); printf("%s ", b);
    }
    printf("] apps=%s", apps ? "[" : "ANY");
    for (CFIndex j = 0; apps && j < CFArrayGetCount(apps); j++) {
      CFDataRef data = NULL; SecTrustedApplicationCopyData((SecTrustedApplicationRef)CFArrayGetValueAtIndex(apps, j), &data);
      if (data) { printf("%.*s ", (int)CFDataGetLength(data), (const char *)CFDataGetBytePtr(data)); CFRelease(data); }
    }
    if (apps) printf("]");
    if (desc) { char b[4096] = ""; CFStringGetCString(desc, b, sizeof b, kCFStringEncodingUTF8); printf(" desc=%.1800s", b); }
    printf("\n");
  }
}
int main(int argc, char **argv) {
  if (argc < 4) return 64;
  const char *cmd = argv[1], *svc = argv[2], *acct = argv[3];
  int ui = argc > 4 && !strcmp(argv[argc - 1], "--ui");
  SecKeychainSetUserInteractionAllowed(ui);
  UInt32 n = 0; void *d = NULL; SecKeychainItemRef it = NULL; OSStatus s = 0;
  if (!strcmp(cmd, "read")) { s = find(svc, acct, &n, &d, NULL); say("read", s); if (!s) printf("bytes=%u\n", n); }
  else if (!strcmp(cmd, "add")) { s = SecKeychainAddGenericPassword(NULL, strlen(svc), svc, strlen(acct), acct, strlen(argv[4]), argv[4], NULL); say("add", s); }
  else if (!strcmp(cmd, "modify")) { s = find(svc, acct, NULL, NULL, &it); say("find-ref", s); if (!s) { s = SecKeychainItemModifyAttributesAndData(it, NULL, strlen(argv[4]), argv[4]); say("modify", s); } }
  else if (!strcmp(cmd, "delete")) { s = find(svc, acct, NULL, NULL, &it); say("find-ref", s); if (!s) { s = SecKeychainItemDelete(it); say("delete", s); } }
  else if (!strcmp(cmd, "acl")) { s = find(svc, acct, NULL, NULL, &it); say("find-ref", s); if (!s) dump_acl(it); }
  return s ? 1 : 0;
}
