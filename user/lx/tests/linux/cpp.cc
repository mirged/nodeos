// A C++ program, dynamically linked against the host's libstdc++ and
// glibc (scripts/build-linux-tests.sh): std::thread, exceptions unwinding
// through libgcc_s, iostreams and the standard containers -- what a game
// engine leans on before it draws anything.
#include <atomic>
#include <iostream>
#include <map>
#include <mutex>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

static int deep(int n)
{
	if (n == 0)
		throw std::runtime_error("from the bottom");
	return deep(n - 1) + 1;
}

int main()
{
	std::cout << "c++: hello from libstdc++ " << __GLIBCXX__ << std::endl;

	std::atomic<long> total{0};
	std::mutex lock;
	std::map<int, int> squares;
	std::vector<std::thread> threads;
	for (int i = 0; i < 6; i++)
		threads.emplace_back([&, i] {
			for (int j = 0; j < 1000; j++)
				total += i;
			std::lock_guard<std::mutex> guard(lock);
			squares[i] = i * i;
		});
	for (auto &t : threads)
		t.join();
	std::cout << "c++: threads total=" << total << " squares=" << squares.size() << std::endl;

	try {
		deep(50);
		std::cout << "c++: no exception" << std::endl;
	} catch (const std::exception &e) {
		std::cout << "c++: caught: " << e.what() << std::endl;
	}

	std::string words;
	for (const char *w : {"tanks", "planes", "ships"})
		words += std::string(w) + " ";
	std::cout << "c++: string: " << words << std::endl;
	std::cout << "c++: done" << std::endl;
	return 0;
}
