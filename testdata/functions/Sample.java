package demo;

interface Shape {
    double area();
}

class Point implements Shape {
    private final double x;
    private final double y;

    Point(double x, double y) {
        this.x = x;
        this.y = y;
    }

    public double area() {
        return x * y;
    }

    public static void main(String[] args) {
        Point point = new Point(3, 4);
        System.out.println(point.area());
    }
}

class Greeter {
    public String greet() {
        return "Hello";
    }
}
