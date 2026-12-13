class Shape:
    def area(self):
        raise NotImplementedError


class Rectangle(Shape):
    def __init__(self, width, height):
        self.width = width
        self.height = height

    def area(self):
        return self.width * self.height


VERSION = "1.0"


def add(a, b):
    return a + b


def main():
    rect = Rectangle(3, 4)
    print(VERSION, add(rect.area(), 1))


if __name__ == "__main__":
    main()
