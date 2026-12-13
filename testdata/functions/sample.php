<?php

namespace Demo;

interface Shape
{
    public function area(): float;
}

class Point implements Shape
{
    public function __construct(
        private float $x,
        private float $y
    ) {
    }

    public function area(): float
    {
        return $this->x * $this->y;
    }

    public static function make(float $x, float $y): self
    {
        return new self($x, $y);
    }
}

function add(float $a, float $b): float
{
    return $a + $b;
}
