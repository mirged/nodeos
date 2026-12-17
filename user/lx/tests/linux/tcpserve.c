/* A plain Linux TCP server, for listening sockets through liblx: bind a
 * port, listen, poll the listener, accept, and echo one line per client,
 * then exit after the number of clients given (default 2). */
#include <arpa/inet.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

int main(int argc, char **argv) {
    int port = argc > 1 ? atoi(argv[1]) : 7000;
    int clients = argc > 2 ? atoi(argv[2]) : 2;
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1;
    setsockopt(listener, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in address = {.sin_family = AF_INET, .sin_port = htons(port)};
    if (bind(listener, (struct sockaddr *)&address, sizeof address) < 0) { perror("tcpserve: bind"); return 1; }
    if (listen(listener, 4) < 0) { perror("tcpserve: listen"); return 1; }
    struct sockaddr_in bound;
    socklen_t length = sizeof bound;
    getsockname(listener, (struct sockaddr *)&bound, &length);
    printf("tcpserve: listening on %d\n", ntohs(bound.sin_port));
    fflush(stdout);
    for (int served = 0; served < clients; served++) {
        struct pollfd ready = {.fd = listener, .events = POLLIN};
        if (poll(&ready, 1, 30000) != 1 || !(ready.revents & POLLIN)) { printf("tcpserve: poll timed out\n"); return 1; }
        struct sockaddr_in peer;
        socklen_t peer_length = sizeof peer;
        int connection = accept(listener, (struct sockaddr *)&peer, &peer_length);
        if (connection < 0) { perror("tcpserve: accept"); return 1; }
        char line[256];
        ssize_t got = 0, n;
        while (got < (ssize_t)sizeof line - 1 && (n = read(connection, line + got, sizeof line - 1 - got)) > 0) {
            got += n;
            if (memchr(line, '\n', got)) break;
        }
        line[got > 0 ? got : 0] = 0;
        char *newline = strchr(line, '\n');
        if (newline) *newline = 0;
        char reply[300];
        int len = snprintf(reply, sizeof reply, "echo: %s\n", line);
        write(connection, reply, len);
        close(connection);
        printf("tcpserve: client %d from %s said %s\n", served + 1, inet_ntoa(peer.sin_addr), line);
        fflush(stdout);
    }
    close(listener);
    printf("tcpserve: done\n");
    return 0;
}
