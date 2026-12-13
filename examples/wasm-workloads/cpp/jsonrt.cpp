// `jsonrt <n> <out.json>`: nlohmann/json 3.12.0 (unchanged, MIT) with C++
// exceptions: builds `n` records, writes them, reads them back, changes and sums them, and
// parses 1,000 broken documents, catching each parse_error.
#include <cstdio>
#include <fstream>
#include <string>

#include "json.hpp"

using nlohmann::json;

int main(int argc, char **argv) {
    if (argc != 3) {
        std::fprintf(stderr, "usage: jsonrt <n> <out.json>\n");
        return 2;
    }
    const int n = std::stoi(argv[1]);
    unsigned long long x = 49;
    auto next = [&x] { x ^= x << 13; x ^= x >> 7; x ^= x << 17; return x; };
    json doc = json::array();
    for (int i = 0; i < n; i++) {
        doc.push_back({{"id", i},
                       {"name", "item-" + std::to_string(next() % 100000)},
                       {"price", static_cast<double>(next() % 100000) / 100.0},
                       {"tags", {next() % 7, next() % 11}},
                       {"ok", next() % 2 == 0}});
    }
    {
        std::ofstream out(argv[2]);
        out << doc.dump(1);
    }
    std::ifstream in(argv[2]);
    json back = json::parse(in);
    double total = 0;
    long tags = 0;
    for (auto &r : back) {
        r["price"] = r["price"].get<double>() * 1.1;
        total += r["price"].get<double>();
        for (auto &t : r["tags"]) tags += t.get<long>();
    }
    int caught = 0;
    for (int i = 0; i < 1000; i++) {
        std::string broken = back[i % n].dump();
        broken.resize(broken.size() - 1 - i % 5);
        try {
            (void)json::parse(broken);
        } catch (const json::parse_error &e) {
            caught++;
        }
    }
    std::printf("jsonrt: %zu records, total %.2f, tags %ld, %d of 1000 broken documents caught\n",
                back.size(), total, tags, caught);
    return 0;
}
