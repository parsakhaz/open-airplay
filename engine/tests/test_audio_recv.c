/* Exercise UxPlay's Windows receive fallback on adapters without kernel timestamps. */
#include <winsock2.h>
#include <stdio.h>
#include <string.h>
#include "raop_ntp.h"

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "FAIL line %d: %s (Winsock error %d)\n", __LINE__, #expr, WSAGetLastError()); \
    return 1; \
} } while (0)

int main(void) {
    WSADATA wsa;
    CHECK(WSAStartup(MAKEWORD(2, 2), &wsa) == 0);
    SOCKET sock = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    CHECK(sock != INVALID_SOCKET);
    DWORD timeout = 2000;
    CHECK(setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, (const char *)&timeout, sizeof(timeout)) == 0);
    struct sockaddr_in local = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int len = sizeof(local);
    CHECK(bind(sock, (struct sockaddr *)&local, len) == 0);
    CHECK(getsockname(sock, (struct sockaddr *)&local, &len) == 0);

    /* A zeroed session has no WSARecvMsg callback, regardless of host settings. */
    kernel_timestamp_session_t session = { .sock_fd = (int)sock };
    uint64_t kernel, clock;
    char packet[16];
    struct sockaddr_storage peer;
    int peer_len = sizeof(peer);
    CHECK(sendto(sock, "sync", 4, 0, (struct sockaddr *)&local, len) == 4);
    CHECK(kernel_timestamp_session_recv(&session, packet, sizeof(packet), &peer, &peer_len,
                                        &kernel, &clock) == 4);
    CHECK(peer_len == sizeof(struct sockaddr_in));
    CHECK(((struct sockaddr_in *)&peer)->sin_port == local.sin_port);

    /* The audio data socket does not request a source address. */
    CHECK(sendto(sock, "audio", 5, 0, (struct sockaddr *)&local, len) == 5);
    CHECK(kernel_timestamp_session_recv(&session, packet, sizeof(packet), NULL, NULL,
                                        &kernel, &clock) == 5);
    CHECK(memcmp(packet, "audio", 5) == 0);
    closesocket(sock);
    WSACleanup();
    puts("test_audio_recv: all checks passed");
    return 0;
}
