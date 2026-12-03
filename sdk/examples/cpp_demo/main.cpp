#include <algorithm>
#include <iostream>
#include <numeric>
#include <stdexcept>
#include <string>
#include <vector>

int main(int argc, char* argv[]) {
    std::cout << "[cpp_demo] NullOS C++ STL Runtime Active!" << std::endl;

    std::vector<std::string> features = {
        "std::vector",
        "std::string",
        "std::iostream",
        "std::algorithm",
        "std::numeric"
    };

    std::sort(features.begin(), features.end());
    std::cout << "[cpp_demo] Sorted STL features (" << features.size() << "):";
    for (const auto& f : features) {
        std::cout << " " << f;
    }
    std::cout << std::endl;

    std::vector<int> nums = {10, 20, 30, 40, 50};
    int sum = std::accumulate(nums.begin(), nums.end(), 0);
    std::cout << "[cpp_demo] Sum of {10,20,30,40,50} = " << sum << std::endl;

    try {
        throw std::runtime_error("test exception");
    } catch (const std::exception& e) {
        std::cout << "[cpp_demo] Caught exception: " << e.what() << std::endl;
    }

    if (argc > 1) {
        std::cout << "[cpp_demo] Args:";
        for (int i = 1; i < argc; ++i) {
            std::cout << " [" << i << "]=" << argv[i];
        }
        std::cout << std::endl;
    }

    return 0;
}
