// Cursor-state evidence. `cur hold`: hide cursor + disassociate, sleep 3 s (to be killed).
// `cur probe [restore]`: report whether the cursor is visible. It also posts a 3 px move
// and warps back. `follows_posted_move` is NOT a valid test of association: a posted
// move moves the cursor even while disassociated (see docs/SAFETY-TESTS.md).
// Build: clang -Wno-deprecated-declarations -o cur cur.c -framework ApplicationServices
#include <ApplicationServices/ApplicationServices.h>
#include <dlfcn.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
typedef int (*DefConn)(void);
typedef int (*SetProp)(int, int, CFStringRef, CFTypeRef);
int main(int argc, char **argv) {
  if (argc < 2) return 2;
  if (!strcmp(argv[1], "hold")) {
    DefConn dc = dlsym(RTLD_DEFAULT, "_CGSDefaultConnection");
    SetProp sp = dlsym(RTLD_DEFAULT, "CGSSetConnectionProperty");
    if (dc && sp) { int c = dc(); sp(c, c, CFSTR("SetsCursorInBackground"), kCFBooleanTrue); }
    CGDisplayHideCursor(0);
    CGAssociateMouseAndMouseCursorPosition(0);
    printf("hold: cursor hidden and mouse disassociated\n"); fflush(stdout);
    sleep(3);
    return 0;
  }
  CGEventRef e0 = CGEventCreate(NULL);
  CGPoint p0 = CGEventGetLocation(e0); CFRelease(e0);
  CGEventRef mv = CGEventCreateMouseEvent(NULL, kCGEventMouseMoved, CGPointMake(p0.x + 3, p0.y), kCGMouseButtonLeft);
  CGEventPost(kCGHIDEventTap, mv); CFRelease(mv);
  usleep(80000);
  CGEventRef e1 = CGEventCreate(NULL);
  CGPoint p1 = CGEventGetLocation(e1); CFRelease(e1);
  CGWarpMouseCursorPosition(p0);
  printf("probe: cursor_visible=%d follows_posted_move=%d (dx=%.0f)\n", CGCursorIsVisible(), p1.x != p0.x, p1.x - p0.x);
  if (argc > 2) CGAssociateMouseAndMouseCursorPosition(1);
  return 0;
}
