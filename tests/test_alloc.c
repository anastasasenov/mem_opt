#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <assert.h>

int main() {

    printf("Starting allocator integration tests...\n");

    /** test1: Basic malloc and free */
    char *p1 = (char *)malloc(32);
    assert(p1 != NULL);
    strcpy(p1, "Hello Slab Allocator!");
    assert(strcmp(p1, "Hello Slab Allocator!") == 0);
    free(p1);

    /** test2: Calloc zero-initialization */
    int *p2 = (int *)calloc(10, sizeof(int));
    assert(p2 != NULL);
    for (int i = 0; i < 10; i++) {
        assert(p2[i] == 0);
    }
    free(p2);

    /** test3: Realloc expansion/shrinking */
    char *p3 = (char *)malloc(50);
    assert(p3 != NULL);
    strcpy(p3, "Testing realloc");
    
    char *p4 = (char *)realloc(p3, 200);
    assert(p4 != NULL);
    assert(strcmp(p4, "Testing realloc") == 0);
    free(p4);

    /** test 4: The edge case !!! */
    void *p5 = malloc(0); /** depends of implementation */
    if (p5) free(p5);

    printf("All integration tests passed successfully!\n");
    return 0;
}
