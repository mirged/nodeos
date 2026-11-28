const char *greeting = "linked from two objects";

int triangle(int n)
{
	return n ? n + triangle(n - 1) : 0;
}
