#include <stdio.h>

struct Point {
    int x;
    int y;
};

enum Color {
    RED,
    GREEN,
};

typedef struct Point Point;

static int add(int a, int b) {
    return a + b;
}

void reset(Point *point) {
    point->x = 0;
    point->y = 0;
}

int main(void) {
    Point point = {3, 4};
    reset(&point);
    int sum = add(point.x, point.y);
    printf("%d\n", sum);
    return 0;
}
