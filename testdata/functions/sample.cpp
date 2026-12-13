#include <string>
#include <utility>

namespace demo {

struct Point {
    int x;
    int y;
};

class Greeter {
public:
    explicit Greeter(std::string name) : name_(std::move(name)) {}

    std::string greet() const {
        return "Hello, " + name_;
    }

private:
    std::string name_;
};

int add(int a, int b) {
    return a + b;
}

}  // namespace demo
