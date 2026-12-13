package main

import "fmt"

// A comment
type Config struct {
	Name string
	Size int
}

func main() {
	cfg := Config{Name: "zpad", Size: 42}
	fmt.Printf("hello, %s (%d)\n", cfg.Name, cfg.Size)
}

// changed externally
