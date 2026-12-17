#include <windows.h>
#include <thread>
#include <stdio.h>
HWND owner;
int downs;
LRESULT CALLBACK proc(HWND h, UINT m, WPARAM w, LPARAM l) {
    if (m == WM_LBUTTONDOWN || m == WM_LBUTTONUP) {
        printf("handler: %x time %d\n", m, GetMessageTime());
        if (m == WM_LBUTTONDOWN) ++downs;
    }
    return DefWindowProcW(h,m,w,l);
}
LRESULT CALLBACK filter(int n, WPARAM w, LPARAM l) {
    if (n == MSGF_MENU) {
        MSG *msg = (MSG*)l;
        if (msg->message == WM_LBUTTONDOWN && WindowFromPoint(msg->pt) == owner) {
            printf("filter outside, time %d\n",msg->time);
            if (EndMenu()) return 1;
        }
    }
    return CallNextHookEx(NULL,n,w,l);
}
void click() {
    Sleep(600); SetCursorPos(140,200); Sleep(100);
    mouse_event(MOUSEEVENTF_LEFTDOWN,0,0,0,0);
    Sleep(50);
    mouse_event(MOUSEEVENTF_LEFTUP,0,0,0,0);
    Sleep(100);
    keybd_event(VK_ESCAPE,0,0,0); keybd_event(VK_ESCAPE,0,KEYEVENTF_KEYUP,0);
}
int main(){
    WNDCLASSW wc={}; wc.lpfnWndProc=proc; wc.hInstance=GetModuleHandleW(NULL); wc.lpszClassName=L"TestWindow";
    RegisterClassW(&wc);
    owner=CreateWindowW(wc.lpszClassName,L"Test",WS_OVERLAPPEDWINDOW|WS_VISIBLE,10,10,700,600,NULL,NULL,wc.hInstance,NULL);
    SetForegroundWindow(owner); UpdateWindow(owner);
    for(int step=0;step<2;++step){
        downs=0; HMENU menu=CreatePopupMenu(); AppendMenuW(menu,0,1,L"Choose");
        HHOOK hook=step?SetWindowsHookExW(WH_MSGFILTER,filter,NULL,GetCurrentThreadId()):NULL;
        std::thread t(click);
        int pick=TrackPopupMenuEx(menu,TPM_RETURNCMD|TPM_RIGHTBUTTON,350,200,owner,NULL);
        printf("step %d pick %d end time %d\n",step,pick,GetMessageTime());
        if (hook) UnhookWindowsHookEx(hook);
        t.join();
        MSG m;
        while(PeekMessageW(&m,NULL,0,0,PM_REMOVE)) { TranslateMessage(&m); DispatchMessageW(&m); }
        printf("step %d received %d down events\n",step,downs);
        DestroyMenu(menu);
    }
}
