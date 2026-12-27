/* binary_trees: builds and walks many short-lived perfect binary trees. Plain
 * single-threaded reference, one malloc per node. usage: binary_trees <n> */
#include <stdio.h>
#include <stdlib.h>

typedef struct Node {
    struct Node *left, *right;
} Node;

static Node *bottom_up(int depth) {
    Node *t = malloc(sizeof *t);
    if (depth > 0) {
        t->left = bottom_up(depth - 1);
        t->right = bottom_up(depth - 1);
    } else {
        t->left = t->right = NULL;
    }
    return t;
}

static int check(const Node *t) {
    if (t->left == NULL) return 1;
    return 1 + check(t->left) + check(t->right);
}

static void drop(Node *t) {
    if (t->left != NULL) {
        drop(t->left);
        drop(t->right);
    }
    free(t);
}

int main(int argc, char **argv) {
    int n = argc > 1 ? atoi(argv[1]) : 10;
    int min_depth = 4;
    int max_depth = min_depth + 2 > n ? min_depth + 2 : n;
    Node *stretch = bottom_up(max_depth + 1);
    printf("stretch tree of depth %d\t check: %d\n", max_depth + 1, check(stretch));
    drop(stretch);
    Node *long_lived = bottom_up(max_depth);
    for (int depth = min_depth; depth <= max_depth; depth += 2) {
        int iterations = 1 << (max_depth - depth + min_depth);
        int total = 0;
        for (int i = 0; i < iterations; i++) {
            Node *t = bottom_up(depth);
            total += check(t);
            drop(t);
        }
        printf("%d\t trees of depth %d\t check: %d\n", iterations, depth, total);
    }
    printf("long lived tree of depth %d\t check: %d\n", max_depth, check(long_lived));
    drop(long_lived);
    return 0;
}
