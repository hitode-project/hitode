/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 network_adapters.c -o network_adapters.exe -liphlpapi -lws2_32 */
#define _WIN32_WINNT 0x0600
#include <winsock2.h>
#include <ws2tcpip.h>
#include <iphlpapi.h>
#include <stdio.h>
#include <stdlib.h>

#define CHECK(condition) do { step++; if (!(condition)) { \
    printf("step %d: error %lu\n", step, error); return step; } } while (0)

/* Exits with a change notification pending. */
static DWORD WINAPI notify(void *overlapped)
{
    HANDLE handle;
    return NotifyAddrChange(&handle, overlapped) != ERROR_IO_PENDING;
}

int main(int argc, char **argv)
{
    int step = 0;
    DWORD error = 0;

    /* An adapter with a hardware address, which copy protection identifies. */
    ULONG size = 0;
    error = GetAdaptersInfo(NULL, &size);
    CHECK(error == ERROR_BUFFER_OVERFLOW && size >= sizeof(IP_ADAPTER_INFO));
    IP_ADAPTER_INFO *info = malloc(size), *ethernet = NULL;
    error = GetAdaptersInfo(info, &size);
    CHECK(error == 0);
    for (IP_ADAPTER_INFO *at = info; at; at = at->Next)
        if (at->AddressLength == 6 && at->AdapterName[0] == '{' && !ethernet)
            ethernet = at;
    CHECK(ethernet && ethernet->Description[0]);

    /* The other views of the adapter agree. */
    MIB_IFROW row = {.dwIndex = ethernet->Index};
    error = GetIfEntry(&row);
    CHECK(error == 0 && row.dwPhysAddrLen == 6 && !memcmp(row.bPhysAddr, ethernet->Address, 6));
    NET_LUID luid;
    NET_IFINDEX index;
    error = ConvertInterfaceIndexToLuid(ethernet->Index, &luid);
    CHECK(error == 0);
    error = ConvertInterfaceLuidToIndex(&luid, &index);
    CHECK(error == 0 && index == ethernet->Index);
    MIB_IPINTERFACE_ROW entry = {.Family = AF_INET, .InterfaceLuid = luid};
    error = GetIpInterfaceEntry(&entry);
    CHECK(error == 0 && entry.InterfaceIndex == ethernet->Index);
    size = 0;
    error = GetAdaptersAddresses(AF_UNSPEC, 0, NULL, NULL, &size);
    CHECK(error == ERROR_BUFFER_OVERFLOW);
    IP_ADAPTER_ADDRESSES *addresses = malloc(size), *found = NULL;
    error = GetAdaptersAddresses(AF_UNSPEC, 0, NULL, addresses, &size);
    CHECK(error == 0);
    for (IP_ADAPTER_ADDRESSES *at = addresses; at; at = at->Next)
        if (at->Luid.Value == luid.Value)
            found = at;
    CHECK(found && found->PhysicalAddressLength == 6);
    CHECK(!memcmp(found->PhysicalAddress, ethernet->Address, 6));

    /* The loopback address and its route. */
    size = 0;
    error = GetIpAddrTable(NULL, &size, FALSE);
    CHECK(error == ERROR_INSUFFICIENT_BUFFER);
    MIB_IPADDRTABLE *table = malloc(size);
    error = GetIpAddrTable(table, &size, FALSE);
    CHECK(error == 0);
    DWORD loopback = 0, best = 0;
    for (DWORD i = 0; i < table->dwNumEntries; i++)
        if (table->table[i].dwAddr == htonl(INADDR_LOOPBACK))
            loopback = table->table[i].dwIndex;
    CHECK(loopback && loopback != ethernet->Index);
    error = GetBestInterface(htonl(INADDR_LOOPBACK), &best);
    CHECK(error == 0 && best == loopback);

    /* A change notification waits until it is cancelled. */
    OVERLAPPED overlapped = {.hEvent = CreateEventA(NULL, TRUE, FALSE, NULL)};
    HANDLE handle = NULL;
    DWORD done;
    error = NotifyAddrChange(&handle, &overlapped);
    CHECK(error == ERROR_IO_PENDING);
    CHECK(WaitForSingleObject(overlapped.hEvent, 50) == WAIT_TIMEOUT);
    CHECK(CancelIPChangeNotify(&overlapped));
    CHECK(WaitForSingleObject(overlapped.hEvent, 5000) == WAIT_OBJECT_0);
    SetLastError(0);
    CHECK(!GetOverlappedResult(handle, &overlapped, &done, FALSE));
    error = GetLastError();
    CHECK(error == ERROR_OPERATION_ABORTED);

    /* A thread's exit cancels its notification. */
    OVERLAPPED orphan = {.hEvent = CreateEventA(NULL, TRUE, FALSE, NULL)};
    HANDLE thread = CreateThread(NULL, 0, notify, &orphan, 0, NULL);
    CHECK(WaitForSingleObject(thread, 5000) == WAIT_OBJECT_0);
    CHECK(GetExitCodeThread(thread, &done) && done == 0);
    CHECK(WaitForSingleObject(orphan.hEvent, 5000) == WAIT_OBJECT_0);

    /* A second process sees the same while this one holds the device. */
    if (argc == 1) {
        char command[MAX_PATH + 8];
        STARTUPINFOA startup = {.cb = sizeof(startup)};
        PROCESS_INFORMATION child;
        snprintf(command, sizeof(command), "\"%s\" child", argv[0]);
        CHECK(CreateProcessA(NULL, command, NULL, NULL, FALSE, 0, NULL, NULL, &startup, &child));
        CHECK(WaitForSingleObject(child.hProcess, 20000) == WAIT_OBJECT_0);
        CHECK(GetExitCodeProcess(child.hProcess, &error) && error == 0);
    }
    return 0;
}
