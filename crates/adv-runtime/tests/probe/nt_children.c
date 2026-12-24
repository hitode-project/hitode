/* Build: i686-w64-mingw32-gcc -O2 -Wall nt_children.c -o nt_children.exe
 * Authored parent/child process and remote memory checks. */
#include <windows.h>
#include <stdio.h>
#include <string.h>
static DWORD WINAPI idle(void *argument) { (void)argument; return 0; }
/* Resumes `thread`, created suspended, with an Esp that leaves no room
 * for its startup frame. */
static BOOL resume_without_stack(HANDLE thread) {
    CONTEXT context={0};
    context.ContextFlags=CONTEXT_CONTROL;
    if(!GetThreadContext(thread,&context)) return FALSE;
    context.Esp=0x1000;
    return SetThreadContext(thread,&context) && ResumeThread(thread)==1;
}
static void check(const char *name, BOOL ok) {
    printf("%s=%s\n",name,ok?"ok":"FAIL"); fflush(stdout);
    if(!ok){printf("error=%lu\n",GetLastError());ExitProcess(1);}
}
/* spec: NT-PROC-2 */
static BOOL session_query(HANDLE process, DWORD session)
{
    typedef LONG (WINAPI *Query)(HANDLE,ULONG,void *,ULONG,ULONG *);
    Query query=(Query)GetProcAddress(GetModuleHandleA("ntdll.dll"),"NtQueryInformationProcess");
    ULONG found[2]={~0u,~0u},length=0;
    if(query(process,24,found,2,NULL)!=(LONG)0xc0000004||query(process,24,found,8,NULL)!=(LONG)0xc0000004) return FALSE;
    if(query((HANDLE)0x7ffc,24,found,4,NULL)!=(LONG)0xc0000008||found[0]!=~0u) return FALSE;
    return query(process,24,found,4,&length)==0&&length==4&&found[0]==session&&found[1]==~0u;
}
/* spec: A64-MEM-13 */
static HANDLE executable_section(void *address, BOOL inherit)
{
    SECURITY_ATTRIBUTES attributes={sizeof(attributes),NULL,TRUE};
    HANDLE section=CreateFileMappingW(INVALID_HANDLE_VALUE,&attributes,PAGE_EXECUTE_READWRITE,0,65536,NULL);
    if(!section) return NULL;
    BYTE *rw=MapViewOfFile(section,FILE_MAP_WRITE,0,0,65536);
    void *rx=MapViewOfFileEx(section,FILE_MAP_READ|FILE_MAP_EXECUTE,0,0,65536,address);
    if(!rw || rx!=address) return NULL;
    const BYTE code[]={0xb8,7,0,0,0,0xc3}; /* mov eax, 7; ret */
    memcpy(rw,code,sizeof(code));
    if(((int (__cdecl *)(void))rx)()!=7) return NULL;
    UnmapViewOfFile(rw);
    if(!SetHandleInformation(section,HANDLE_FLAG_INHERIT,inherit?HANDLE_FLAG_INHERIT:0)) return NULL;
    return section;
}

int main(void) {
    char exe[MAX_PATH], command[MAX_PATH+32];
    STARTUPINFOA startup={sizeof(startup)};
    PROCESS_INFORMATION child;
    DWORD code, old;
    SIZE_T transferred;
    void *remote;
    char bytes[16]={0};
    HANDLE remote_thread, pipe_read, pipe_write, sections[4];
    SECURITY_ATTRIBUTES security={sizeof(security),NULL,TRUE};
    CONTEXT context={0};
    MEMORY_BASIC_INFORMATION memory;
    if(strstr(GetCommandLineA(),"--pipe") || strstr(GetCommandLineA(),"--loop")) {
        WriteFile(GetStdHandle(STD_OUTPUT_HANDLE),"ready",5,&code,NULL);
        if(strstr(GetCommandLineA(),"--loop")) for(;;) Sleep(10);
        return 42;
    }
    if(strstr(GetCommandLineA(),"--child")) return 37;
    if(strstr(GetCommandLineA(),"--stackless")) {
        HANDLE thread=CreateThread(NULL,0,idle,NULL,CREATE_SUSPENDED,NULL);
        if(!thread || !resume_without_stack(thread)) return 2;
        WaitForSingleObject(thread,30000);
        return 38;
    }
    sections[0]=executable_section((void *)0x33000000,TRUE);
    sections[1]=executable_section((void *)0x33010000,FALSE);
    sections[2]=executable_section((void *)0x33020000,TRUE);
    sections[3]=executable_section((void *)0x33030000,FALSE);
    check("coherent_sections",sections[0]&&sections[1]&&sections[2]&&sections[3]);
    GetModuleFileNameA(NULL,exe,sizeof(exe));
    snprintf(command,sizeof(command),"\"%s\" --child",exe);
    check("create_process",CreateProcessA(NULL,command,NULL,NULL,FALSE,0,NULL,NULL,&startup,&child));
    check("wait_child",WaitForSingleObject(child.hProcess,30000)==WAIT_OBJECT_0);
    check("child_exit",GetExitCodeProcess(child.hProcess,&code)&&code==37);
    CloseHandle(child.hThread);CloseHandle(child.hProcess);
    CloseHandle(sections[0]);CloseHandle(sections[1]);
    check("create_suspended",CreateProcessA(NULL,command,NULL,NULL,TRUE,CREATE_SUSPENDED,NULL,NULL,&startup,&child));
    CloseHandle(sections[2]);CloseHandle(sections[3]);
    check("child_session",ProcessIdToSessionId(GetCurrentProcessId(),&old)&&ProcessIdToSessionId(child.dwProcessId,&code)&&code==old);
    check("session_query",session_query(child.hProcess,old));
    context.ContextFlags=CONTEXT_INTEGER|CONTEXT_CONTROL;
    check("get_context",GetThreadContext(child.hThread,&context)&&context.Eax!=0);
    check("set_context",SetThreadContext(child.hThread,&context));
    remote=VirtualAllocEx(child.hProcess,NULL,4096,MEM_COMMIT|MEM_RESERVE,PAGE_READWRITE);
    check("remote_allocate",remote!=NULL);
    check("remote_write",WriteProcessMemory(child.hProcess,remote,"version.dll",12,&transferred)&&transferred==12);
    check("remote_read",ReadProcessMemory(child.hProcess,remote,bytes,12,&transferred)&&transferred==12&&!strcmp(bytes,"version.dll"));
    check("remote_query",VirtualQueryEx(child.hProcess,remote,&memory,sizeof(memory))==sizeof(memory)&&memory.State==MEM_COMMIT);
    check("remote_protect",VirtualProtectEx(child.hProcess,remote,4096,PAGE_READONLY,&old)&&old==PAGE_READWRITE);
    remote_thread=CreateRemoteThread(child.hProcess,NULL,0,(LPTHREAD_START_ROUTINE)GetProcAddress(GetModuleHandleA("kernel32.dll"),"LoadLibraryA"),remote,0,NULL);
    check("remote_thread",remote_thread!=NULL);
    check("remote_thread_wait",WaitForSingleObject(remote_thread,30000)==WAIT_OBJECT_0);
    check("remote_load_library",GetExitCodeThread(remote_thread,&code)&&code!=0);
    CloseHandle(remote_thread);
    check("remote_free",VirtualFreeEx(child.hProcess,remote,0,MEM_RELEASE));
    check("resume_child",ResumeThread(child.hThread)==1);
    check("suspended_child_wait",WaitForSingleObject(child.hProcess,30000)==WAIT_OBJECT_0);
    check("suspended_child_exit",GetExitCodeProcess(child.hProcess,&code)&&code==37);
    CloseHandle(child.hThread);CloseHandle(child.hProcess);
    check("create_pipe",CreatePipe(&pipe_read,&pipe_write,&security,0)&&SetHandleInformation(pipe_read,HANDLE_FLAG_INHERIT,0));
    startup.dwFlags=STARTF_USESTDHANDLES;
    startup.hStdOutput=pipe_write;startup.hStdError=pipe_write;
    snprintf(command,sizeof(command),"\"%s\" --pipe",exe);
    check("pipe_child",CreateProcessA(NULL,command,NULL,NULL,TRUE,0,NULL,NULL,&startup,&child));
    CloseHandle(pipe_write);
    check("pipe_read",ReadFile(pipe_read,bytes,5,&code,NULL)&&code==5&&!memcmp(bytes,"ready",5));
    CloseHandle(pipe_read);
    check("pipe_child_wait",WaitForSingleObject(child.hProcess,30000)==WAIT_OBJECT_0);
    check("pipe_child_exit",GetExitCodeProcess(child.hProcess,&code)&&code==42);
    CloseHandle(child.hThread);CloseHandle(child.hProcess);
    check("loop_pipe",CreatePipe(&pipe_read,&pipe_write,&security,0)&&SetHandleInformation(pipe_read,HANDLE_FLAG_INHERIT,0));
    startup.hStdOutput=pipe_write;startup.hStdError=pipe_write;
    snprintf(command,sizeof(command),"\"%s\" --loop",exe);
    check("loop_child",CreateProcessA(NULL,command,NULL,NULL,TRUE,0,NULL,NULL,&startup,&child));
    CloseHandle(pipe_write);
    check("loop_ready",ReadFile(pipe_read,bytes,5,&code,NULL)&&code==5);
    CloseHandle(pipe_read);
    check("running_suspend",SuspendThread(child.hThread)==0);
    context.ContextFlags=CONTEXT_INTEGER|CONTEXT_CONTROL;
    check("running_context",GetThreadContext(child.hThread,&context));
    check("running_resume",ResumeThread(child.hThread)==1);
    check("terminate_child",TerminateProcess(child.hProcess,41));
    check("terminated_wait",WaitForSingleObject(child.hProcess,30000)==WAIT_OBJECT_0);
    check("terminated_exit",GetExitCodeProcess(child.hProcess,&code)&&code==41);
    CloseHandle(child.hThread);CloseHandle(child.hProcess);
    /* spec: PROC-CREATE-5 */
    snprintf(command,sizeof(command),"\"%s\" --child",exe);
    check("stackless_main",CreateProcessA(NULL,command,NULL,NULL,FALSE,CREATE_SUSPENDED,NULL,NULL,&startup,&child)
          &&resume_without_stack(child.hThread));
    check("stackless_main_wait",WaitForSingleObject(child.hProcess,30000)==WAIT_OBJECT_0);
    check("stackless_main_exit",GetExitCodeProcess(child.hProcess,&code)&&code==STATUS_ACCESS_VIOLATION);
    CloseHandle(child.hThread);CloseHandle(child.hProcess);
    snprintf(command,sizeof(command),"\"%s\" --stackless",exe);
    check("stackless_thread",CreateProcessA(NULL,command,NULL,NULL,FALSE,0,NULL,NULL,&startup,&child));
    check("stackless_thread_wait",WaitForSingleObject(child.hProcess,30000)==WAIT_OBJECT_0);
    check("stackless_thread_exit",GetExitCodeProcess(child.hProcess,&code)&&code==STATUS_ACCESS_VIOLATION);
    CloseHandle(child.hThread);CloseHandle(child.hProcess);
    return 0;
}
