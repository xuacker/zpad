package main

import "fmt"

type Point struct {
	X int
	Y int
}

type Shape interface {
	Area() int
}

func (p Point) Area() int {
	return p.X * p.Y
}

func add(a int, b int) int {
	return a + b
}

func main() {
	point := Point{X: 3, Y: 4}
	fmt.Println(add(point.X, point.Y), point.Area())
}
