"""Bounded MPC-HC WM_COPYDATA API for an explicitly chosen subtitle track.

Controls only the newly launched /new process, without changing player settings.
Ambiguous track labels fail instead of guessing an embedded/external track index.
"""
import ctypes
from ctypes import wintypes
import os
from pathlib import Path
import struct
import time
import uuid

CONNECT = 0x50000000
TRACKS = 0x50000004
CURRENT = 0x5000000D
GET_TRACKS = 0xA0003000
SET_TRACK = 0xA0002005
GET_CURRENT = 0xA0003008
OPEN_FILE = 0xA0000000


def track_names(value):
    parts=[];part='';i=0
    while i<len(value):
        if value[i:i+2]=='\\|':part+='|';i+=2
        elif value[i]=='|':parts.append(part);part='';i+=1
        else:part+=value[i];i+=1
    parts.append(part)
    try:return parts[:-1],int(parts[-1])
    except ValueError:return [],-2


def matching_track(names, subtitle, allowed_indices=None):
    path=Path(subtitle)
    keys={path.name.casefold(),path.stem.casefold()}
    matches=[]
    for index,name in enumerate(names):
        if allowed_indices is not None and index not in allowed_indices:continue
        value=name.casefold().strip()
        if any(value==key or value.startswith(key+' ') or value.endswith(' '+key)
               or '['+key+']' in value or '('+key+')' in value for key in keys):
            matches.append(index)
    return matches[0] if len(matches)==1 else None


class Control:
    def __init__(self):
        if os.name!='nt':raise OSError('MPC-HC control requires Windows')
        self.user=ctypes.WinDLL('user32',use_last_error=True)
        self.kernel=ctypes.WinDLL('kernel32',use_last_error=True)
        self.user.DefWindowProcW.restype=ctypes.c_ssize_t
        self.user.CreateWindowExW.restype=wintypes.HWND
        self.user.CreateWindowExW.argtypes=[wintypes.DWORD,wintypes.LPCWSTR,wintypes.LPCWSTR,wintypes.DWORD,
            ctypes.c_int,ctypes.c_int,ctypes.c_int,ctypes.c_int,wintypes.HWND,wintypes.HMENU,wintypes.HINSTANCE,ctypes.c_void_p]
        self.user.DefWindowProcW.argtypes=[wintypes.HWND,wintypes.UINT,wintypes.WPARAM,wintypes.LPARAM]
        self.user.DispatchMessageW.argtypes=[ctypes.POINTER(wintypes.MSG)]
        self.user.DispatchMessageW.restype=ctypes.c_ssize_t
        self.user.UnregisterClassW.argtypes=[wintypes.LPCWSTR,wintypes.HINSTANCE]
        self.kernel.GetModuleHandleW.restype=wintypes.HINSTANCE
        self.user.GetWindowThreadProcessId.argtypes=[wintypes.HWND,ctypes.POINTER(wintypes.DWORD)]
        self.user.DestroyWindow.argtypes=[wintypes.HWND]
        self.user.SendMessageTimeoutW.argtypes=[wintypes.HWND,wintypes.UINT,wintypes.WPARAM,wintypes.LPARAM,wintypes.UINT,wintypes.UINT,ctypes.POINTER(ctypes.c_size_t)]
        callback=ctypes.WINFUNCTYPE(ctypes.c_ssize_t,wintypes.HWND,wintypes.UINT,wintypes.WPARAM,wintypes.LPARAM)
        class CopyData(ctypes.Structure):
            _fields_=[('command',ctypes.c_size_t),('size',wintypes.DWORD),('data',ctypes.c_void_p)]
        self.CopyData=CopyData
        self.pid=None;self.player=None;self.names=[];self.current=None;self.track_response=False;self.connected=False
        @callback
        def receive(hwnd,message,wparam,lparam):
            if message==0x4A and lparam and self.pid:
                sender=wintypes.DWORD()
                self.user.GetWindowThreadProcessId(wintypes.HWND(wparam),ctypes.byref(sender))
                if sender.value==self.pid:
                    payload=CopyData.from_address(lparam)
                    if payload.data and 0<payload.size<=131072 and payload.size%2==0:
                        value=ctypes.wstring_at(payload.data,payload.size//2).rstrip('\0')
                        self.player=wparam
                        if payload.command==CONNECT:self.connected=True
                        if payload.command==TRACKS:
                            self.names,self.current=track_names(value);self.track_response=True
                        elif payload.command==CURRENT:
                            try:self.current=int(value)
                            except ValueError:pass
                    return 1
            return self.user.DefWindowProcW(wintypes.HWND(hwnd),message,wintypes.WPARAM(wparam),wintypes.LPARAM(lparam))
        self.receive=receive
        class WindowClass(ctypes.Structure):
            _fields_=[('style',wintypes.UINT),('proc',callback),('class_extra',ctypes.c_int),('window_extra',ctypes.c_int),
                      ('instance',wintypes.HINSTANCE),('icon',wintypes.HICON),('cursor',wintypes.HANDLE),('background',wintypes.HBRUSH),
                      ('menu',wintypes.LPCWSTR),('name',wintypes.LPCWSTR)]
        self.instance=self.kernel.GetModuleHandleW(None)
        self.name='TorrentXSubtitle-'+uuid.uuid4().hex
        self.window_class=WindowClass(0,self.receive,0,0,self.instance,None,None,None,None,self.name)
        if not self.user.RegisterClassW(ctypes.byref(self.window_class)):raise ctypes.WinError(ctypes.get_last_error())
        # Use a hidden top-level host window, as MPC's /slave API expects from
        # controller applications. Never show it or alter the player's settings.
        self.hwnd=self.user.CreateWindowExW(0,self.name,self.name,0,0,0,0,0,None,None,self.instance,None)
        if not self.hwnd:raise ctypes.WinError(ctypes.get_last_error())

    def pump(self):
        message=wintypes.MSG()
        while self.user.PeekMessageW(ctypes.byref(message),None,0,0,1):
            self.user.TranslateMessage(ctypes.byref(message));self.user.DispatchMessageW(ctypes.byref(message))

    @property
    def command_handle(self):
        # MPC parses /slave with _ttoi and IntToPtr, including on 64-bit builds.
        return str(ctypes.c_int32(self.hwnd).value)

    def send(self,command,value=''):
        if not self.player:return False
        text=ctypes.create_unicode_buffer(value)
        payload=self.CopyData(command,ctypes.sizeof(text),ctypes.cast(text,ctypes.c_void_p))
        result=ctypes.c_size_t()
        return bool(self.user.SendMessageTimeoutW(wintypes.HWND(self.player),0x4A,self.hwnd,ctypes.addressof(payload),2,500,ctypes.byref(result)))

    def find_player_window(self):
        callback=ctypes.WINFUNCTYPE(wintypes.BOOL,wintypes.HWND,wintypes.LPARAM)
        found=[]
        @callback
        def check(hwnd,_):
            pid=wintypes.DWORD();self.user.GetWindowThreadProcessId(hwnd,ctypes.byref(pid))
            if pid.value==self.pid:
                name=ctypes.create_unicode_buffer(128)
                self.user.GetClassNameW(wintypes.HWND(hwnd),name,128)
                if name.value=='MediaPlayerClassicW':found.append(hwnd)
            return True
        self.user.EnumWindows(check,0)
        return found[0] if len(found)==1 else None

    def bind_player(self):
        # MPC's documented inter-instance command-line message is a DWORD
        # argument count followed by NUL-terminated UTF-16 strings. Send it once
        # to the exact /new process, binding its API before opening the media.
        args=['/slave',self.command_handle]
        data=struct.pack('<I',len(args))+''.join(arg+'\0' for arg in args).encode('utf-16-le')
        buffer=ctypes.create_string_buffer(data)
        payload=self.CopyData(0x6ABE51,len(data),ctypes.cast(buffer,ctypes.c_void_p))
        result=ctypes.c_size_t()
        delivered=self.user.SendMessageTimeoutW(wintypes.HWND(self.player),0x4A,0,ctypes.addressof(payload),2,1000,ctypes.byref(result))
        if not delivered or not result.value:
            raise ValueError('MPC-HC did not acknowledge opening the selected media')

    def select(self,pid,subtitle,subtitles,media_file,timeout=8):
        self.pid=pid;deadline=time.monotonic()+timeout;sent=None;queried=0;bound=False;opened=False
        while time.monotonic()<deadline:
            self.pump()
            if not bound:
                self.player=self.find_player_window()
                if self.player:
                    bound=True
                    self.bind_player()
            if self.connected and not opened:
                opened=True
                if not self.send(OPEN_FILE,media_file):raise ValueError('MPC-HC did not accept the selected media')
            if opened and time.monotonic()-queried>=.1:
                if sent is None:
                    self.send(GET_TRACKS)
                    index=None
                    if self.track_response and len(self.names)>=len(subtitles):
                        # MPC appends the explicitly supplied single-track text
                        # subtitles after embedded tracks. Require every label
                        # to match that ordered suffix, not just a language name.
                        start=len(self.names)-len(subtitles)
                        valid=all(matching_track(self.names,path,{start+i})==start+i for i,path in enumerate(subtitles))
                        if valid:index=matching_track(self.names,subtitle,set(range(start,len(self.names))))
                    if index is not None:
                        sent=index;self.current=None;self.send(SET_TRACK,str(index));self.send(GET_TRACKS)
                else:self.send(GET_TRACKS)
                queried=time.monotonic()
            if sent is not None and self.current==sent:return {'index':sent,'name':self.names[sent]}
            time.sleep(.01)
        raise ValueError('MPC-HC did not confirm the requested subtitle; no track was guessed')

    def close(self):
        self.user.DestroyWindow(self.hwnd)
        self.user.UnregisterClassW(self.name,self.instance)
