# Makefile - builds chlab from the C++20 sources in this directory.
#
# Single `make` builds every translation unit, links the binary here and copies
# it to ../chlab (the path the parity tools expect). No third-party headers or
# libraries: g++ -std=c++20 with the C++ standard library and POSIX only.

CXX      ?= g++
CXXFLAGS ?= -std=c++20 -O2 -Wall -Wextra
LDFLAGS  ?=

SRC := $(wildcard *.cpp)
OBJ := $(SRC:.cpp=.o)
HDR := $(wildcard *.h)
BIN := chlab
TARGET := ../chlab

.PHONY: all clean

all: $(TARGET)

$(TARGET): $(BIN)
	cp -f $(BIN) $(TARGET)
	chmod +x $(TARGET)

$(BIN): $(OBJ)
	$(CXX) $(CXXFLAGS) -o $@ $(OBJ) $(LDFLAGS)

%.o: %.cpp $(HDR)
	$(CXX) $(CXXFLAGS) -c $< -o $@

clean:
	rm -f $(OBJ) $(BIN)
