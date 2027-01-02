# Contracts

Put a decision here when the Engine, Harness and Host must agree given the same inputs. A contract must work independently of its siblings, including in builds and tests. Put shared values and their intrinsic checks in Types. Return typed failures with the originating constraint and the offending input. Keep validation independent of when callers run it. Leave presentation, discovery and outside work to callers.
