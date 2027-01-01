using UnrealBuildTool;

public class WuSourceCodeAccess : ModuleRules
{
	public WuSourceCodeAccess(ReadOnlyTargetRules Target) : base(Target)
	{
		PCHUsage = PCHUsageMode.UseExplicitOrSharedPCHs;

		PrivateDependencyModuleNames.AddRange(new string[]
		{
			"Core",
			"CoreUObject",
			"Engine",
			"Slate",
			"SlateCore",
			"SourceCodeAccess",
			"Projects",
			"UnrealEd",
		});
	}
}
