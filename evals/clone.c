#include <sys/clonefile.h>
#include <stdio.h>
int main(int n, char **v) {
    if (n != 3) return 2;
    if (clonefile(v[1], v[2], CLONE_NOFOLLOW) == 0) return 0;
    perror("clonefile");
    return 1;
}
