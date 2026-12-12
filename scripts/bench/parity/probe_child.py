import ctypes, time, sys, os
d1=int(sys.argv[1]); d2=int(sys.argv[2]); out=sys.argv[3]
lib=ctypes.CDLL("libX11.so.6")
lib.XOpenDisplay.restype=ctypes.c_void_p; lib.XOpenDisplay.argtypes=[ctypes.c_char_p]
lib.XDefaultRootWindow.restype=ctypes.c_ulong; lib.XDefaultRootWindow.argtypes=[ctypes.c_void_p]
lib.XCreateSimpleWindow.restype=ctypes.c_ulong
lib.XCreateSimpleWindow.argtypes=[ctypes.c_void_p,ctypes.c_ulong,ctypes.c_int,ctypes.c_int,ctypes.c_uint,ctypes.c_uint,ctypes.c_uint,ctypes.c_ulong,ctypes.c_ulong]
lib.XMapWindow.argtypes=[ctypes.c_void_p,ctypes.c_ulong]
lib.XClearWindow.argtypes=[ctypes.c_void_p,ctypes.c_ulong]
lib.XSetWindowBackground.argtypes=[ctypes.c_void_p,ctypes.c_ulong,ctypes.c_ulong]
lib.XFlush.argtypes=[ctypes.c_void_p]
dpy=lib.XOpenDisplay(None); root=lib.XDefaultRootWindow(dpy)
import os as _o
w=int(_o.environ.get("PW","640")); h=int(_o.environ.get("PH","480"))
win=lib.XCreateSimpleWindow(dpy,root,10,10,w,h,0,0,0)
time.sleep(d1/1000.0)
t_map=time.perf_counter()
lib.XMapWindow(dpy,win); lib.XFlush(dpy)
time.sleep(d2/1000.0)
t_paint=time.perf_counter()
lib.XSetWindowBackground(dpy,win,0xFFFFFF); lib.XClearWindow(dpy,win); lib.XFlush(dpy)
open(out,"w").write(f"{t_map} {t_paint}\n")
time.sleep(1.5)
